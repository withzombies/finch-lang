//! Context-aware `textDocument/completion`:
//! 1. Dot-member completion (`receiver.`) with incomplete-source recovery
//! 2. Leading-dot enum case completion (`.`)
//! 3. Identifier, prelude, stdlib module, and Finch keyword completion.

use std::collections::HashSet;

use finch_diagnostics::{BytePos, FileId};
use finch_sema::collect::{DefKind, FuncSig, SemaContext};
use finch_sema::{DefId, IntKind, ModuleId, Ty, WellKnown};
use finch_syntax::lexer::token::{Token, TokenKind};

use crate::analysis::cursor_tokens::{CursorTokens, DotSite};
use crate::analysis::member_lookup::{
    DotReceiver, MethodSource, ReceiverPatchMode, ReceiverQuery, dot_receiver_candidates,
    enum_cases_for_type, instance_methods_on_ty, leading_dot_enums, names_a_value,
    resolve_receiver_ty, static_inherent_methods, static_primitive_methods,
    unwrap_optional_chain_ty, visible_synthesized_copy,
};
use crate::analysis::{
    MemberwiseOp, STDLIB_MODULES, builtin_properties_for_ty, find_enclosing_function,
    find_innermost_expr, format_func_sig, in_test_body, is_visible_from, keyword_completions,
    native_doc_for_def, native_doc_for_enum_case, struct_memberwise_params,
};
use crate::position::utf16_pos_to_byte_offset_str;
use crate::protocol::{
    CompletionItem, CompletionItemKind, CompletionList, MarkupContent, Position,
};
use crate::workspace::{AnalysisSnapshot, Workspace};

/// Classification of the completion trigger context at the cursor.
enum CompletionTrigger<'a> {
    /// Module-name completion inside an `import <prefix>` declaration.
    ImportModule { prefix: &'a str },
    /// Dot member access (`receiver.` or `receiver?.` or `receiver.prefix`).
    DotMember { site: DotSite<'a>, prefix: &'a str },
    /// Leading-dot enum shorthand (`.` or `.prefix`).
    LeadingDot { prefix: &'a str },
    /// General identifier / type / keyword completion.
    Identifier { prefix: &'a str },
}

/// Computes `textDocument/completion` for `(uri, pos)`.
pub fn complete_at(workspace: &mut Workspace, uri: &str, pos: Position) -> CompletionList {
    let Some(text) = workspace.document_text(uri) else {
        return CompletionList {
            is_incomplete: false,
            items: Vec::new(),
        };
    };
    let Some(snap) = workspace.snapshot_for_uri(uri) else {
        return CompletionList {
            is_incomplete: false,
            items: Vec::new(),
        };
    };
    let last_good = workspace.last_good_for_uri(uri);

    let cursor_byte = utf16_pos_to_byte_offset_str(&text, pos).min(text.len());

    let file_id = snap.file_id_for_uri(uri);
    if text
        .get(..cursor_byte)
        .is_some_and(|before| before.ends_with(':'))
        && let Some(fid) = file_id
        && let Some(items) = format_presentations(&snap, fid, BytePos::new(cursor_byte as u32))
    {
        return CompletionList {
            is_incomplete: false,
            items,
        };
    }
    let mod_id = file_id
        .and_then(|fid| snap.module_for_file(fid))
        .unwrap_or(snap.ctx.root_module);

    let in_test =
        file_id.is_some_and(|id| in_test_body(&snap, id, BytePos::new(cursor_byte as u32)));
    // Nothing completes in the text of a string or in a comment.
    let trigger = CursorTokens::before(&text, cursor_byte);
    let items = match trigger.as_ref().and_then(classify_trigger) {
        None => Vec::new(),
        Some(CompletionTrigger::ImportModule { prefix }) => {
            complete_import_module(&snap, mod_id, prefix)
        }
        Some(CompletionTrigger::DotMember { site, prefix }) => {
            let query = ReceiverQuery {
                workspace,
                snap: &snap,
                last_good: last_good.as_deref(),
                uri,
                text: &text,
                file_id,
                mod_id,
            };
            complete_dot_member(&query, in_test, &site, prefix)
        }
        Some(CompletionTrigger::LeadingDot { prefix }) => {
            complete_leading_dot(&snap, mod_id, prefix, in_test)
        }
        Some(CompletionTrigger::Identifier { prefix }) => complete_identifiers(
            &snap,
            last_good.as_deref(),
            file_id,
            mod_id,
            BytePos::new(cursor_byte as u32),
            prefix,
            in_test,
        ),
    };

    CompletionList {
        is_incomplete: false,
        items,
    }
}

/// Only a field's own colon starts the presentation. A call label or
/// dictionary key inside the expression keeps regular Finch completion.
fn format_presentations(
    snap: &AnalysisSnapshot,
    file: FileId,
    pos: BytePos,
) -> Option<Vec<CompletionItem>> {
    use finch_sema::hir::{HirExprKind, HirStringPart};
    let function = find_enclosing_function(snap, file, pos)?;
    let (expr, _) = find_innermost_expr(function, file, pos)?;
    let HirExprKind::InterpolatedString(parts) = &expr.kind else {
        return None;
    };
    let field = parts.iter().find_map(|part| match part {
        HirStringPart::Formatted(field) if field.spec.colon.is_some_and(|span| span.end == pos) => {
            Some(field)
        }
        _ => None,
    })?;
    let choices: &[(&str, &str)] = match (&field.value.ty, field.conversion) {
        (Ty::Int(_), None) => &[
            ("d", "Decimal"),
            (",d", "Decimal with thousands separators"),
            ("b", "Binary"),
            ("o", "Octal"),
            ("x", "Hexadecimal"),
            ("X", "Uppercase hexadecimal"),
            ("#06x", "Padded hexadecimal with prefix"),
        ],
        (Ty::Float64, None) => &[
            ("f", "Fixed point"),
            ("F", "Uppercase fixed point"),
            ("e", "Scientific"),
            ("E", "Uppercase scientific"),
            ("g", "General"),
            ("G", "Uppercase general"),
            ("%", "Percentage"),
            (".2f", "Two decimal places"),
            (".1%", "Percentage with one decimal place"),
        ],
        (Ty::Bool, None) => &[],
        _ => &[
            ("s", "Text"),
            ("<", "Left align"),
            (">", "Right align"),
            ("^", "Center"),
        ],
    };
    Some(
        choices
            .iter()
            .map(|&(code, detail)| CompletionItem {
                label: code.to_owned(),
                kind: Some(CompletionItemKind::Value as u8),
                detail: Some(detail.to_owned()),
                documentation: None,
                sort_text: None,
                filter_text: None,
                insert_text: Some(code.to_owned()),
                insert_text_format: None,
            })
            .collect(),
    )
}

fn classify_trigger<'a>(tokens: &CursorTokens<'a>) -> Option<CompletionTrigger<'a>> {
    if !tokens.in_code() {
        return None;
    }
    // Before the dot rules, so that `import pkg.` offers modules.
    if let Some(prefix) = tokens.import_path() {
        return Some(CompletionTrigger::ImportModule { prefix });
    }

    // The name or number that is being typed.
    let all = tokens.tokens();
    let typed = tokens.touching().filter(|&index| {
        let number = |token: &Token| {
            matches!(
                token.kind,
                TokenKind::IntLit { .. } | TokenKind::FloatLit { .. }
            )
        };
        tokens.word(index).is_some() || all.get(index).is_some_and(number)
    });
    let prefix = typed.and_then(|index| all.get(index));
    let prefix = prefix.map_or("", |token| tokens.text_of(token));

    // A second dot makes a range operator (`..<`, `...`) that is not finished.
    let range = |dot: usize| {
        let before = dot.checked_sub(1).and_then(|index| all.get(index));
        before.is_some_and(|token| token.kind == TokenKind::Dot)
            && all.get(dot).is_some_and(|t| !t.has_leading_whitespace)
    };
    let dot = tokens.dot_before(typed.unwrap_or(all.len()));
    Some(
        match dot
            .filter(|&dot| !range(dot))
            .and_then(|dot| tokens.dot_site(dot))
        {
            Some(site) if site.has_receiver => CompletionTrigger::DotMember { site, prefix },
            Some(_) => CompletionTrigger::LeadingDot { prefix },
            None => CompletionTrigger::Identifier { prefix },
        },
    )
}

struct DotCollector<'a> {
    ctx: &'a SemaContext,
    snap: &'a AnalysisSnapshot,
    mod_id: ModuleId,
    in_test: bool,
    prefix_lower: String,
    seen: HashSet<String>,
    items: Vec<CompletionItem>,
}

impl<'a> DotCollector<'a> {
    fn new(snap: &'a AnalysisSnapshot, mod_id: ModuleId, in_test: bool, prefix: &str) -> Self {
        Self {
            ctx: &snap.ctx,
            snap,
            mod_id,
            in_test,
            prefix_lower: prefix.to_ascii_lowercase(),
            seen: HashSet::new(),
            items: Vec::new(),
        }
    }

    fn matches_prefix(&self, name: &str) -> bool {
        self.prefix_lower.is_empty() || name.to_ascii_lowercase().starts_with(&self.prefix_lower)
    }

    fn push_item(&mut self, key: String, item: CompletionItem) {
        if !self.matches_prefix(&item.label) {
            return;
        }
        if self.seen.insert(key) {
            self.items.push(item);
        }
    }

    fn push_func_sig(&mut self, sig: &FuncSig, kind: CompletionItemKind, sort_group: &str) {
        let label = format_completion_callable_label(sig);
        let detail = format_func_sig(self.ctx, sig);
        let doc = self
            .snap
            .doc_for_span(sig.span)
            .or_else(|| {
                self.snap
                    .external_def_docs
                    .get(&sig.def_id)
                    .map(String::as_str)
            })
            .or_else(|| native_doc_for_def(self.ctx, sig.def_id))
            .map(MarkupContent::markdown);
        let property = sig.callable_key.is_property;
        let key = format!(
            "{}:{}",
            if property { "prop" } else { "fn" },
            sig.callable_key.selector_string()
        );
        let kind = if property {
            CompletionItemKind::Property
        } else {
            kind
        };
        let sort_text = format!("{sort_group}_{label}");
        self.push_item(
            key,
            CompletionItem {
                label,
                kind: Some(kind as u8),
                detail: Some(detail),
                documentation: doc,
                sort_text: Some(sort_text),
                filter_text: Some(sig.name.clone()),
                insert_text: Some(sig.name.clone()),
                insert_text_format: None,
            },
        );
    }

    fn collect_type_members(&mut self, receiver_ty: &Ty, is_self: bool) {
        // 1. Built-in properties (`count`, `isEmpty`, `utf8`, `scalars`, `first`, `last`, `isSome`, `isOk`, ...).
        for (prop_name, prop_ty, prop_doc) in builtin_properties_for_ty(self.ctx, receiver_ty) {
            self.push_item(
                format!("prop:{prop_name}"),
                CompletionItem {
                    detail: Some(prop_ty),
                    documentation: Some(MarkupContent::markdown(prop_doc)),
                    ..CompletionItem::named(&prop_name, CompletionItemKind::Property, "0")
                },
            );
        }

        // 2. Tuple labeled fields.
        if let Ty::Tuple(fields) = receiver_ty {
            for (idx, tf) in fields.iter().enumerate() {
                let name = tf.label.clone().unwrap_or_else(|| idx.to_string());
                self.push_item(
                    format!("field:{name}"),
                    CompletionItem {
                        detail: Some(self.ctx.display_ty(&tf.ty)),
                        ..CompletionItem::named(&name, CompletionItemKind::Field, "0")
                    },
                );
            }
        }

        // 3. Struct/Class stored fields, computed properties, synthesized `copy(...)`.
        if let Some(def_id) = receiver_ty.nominal_def() {
            let owner = self.ctx.def_module(def_id).unwrap_or(self.mod_id);
            let hidden = self.ctx.is_actor(receiver_ty) && !is_self;
            for f in self.ctx.stored_fields(def_id) {
                if hidden || !is_visible_from(f.vis, owner, self.mod_id) {
                    continue;
                }
                let doc = self.snap.doc_for_span(f.span).map(MarkupContent::markdown);
                self.push_item(
                    format!("field:{}", f.name),
                    CompletionItem {
                        detail: Some(self.ctx.display_ty(&f.ty)),
                        documentation: doc,
                        ..CompletionItem::named(&f.name, CompletionItemKind::Field, "0")
                    },
                );
            }
            for prop in self.ctx.computed_properties(def_id) {
                if !is_visible_from(prop.vis, owner, self.mod_id) {
                    continue;
                }
                let doc = self
                    .snap
                    .doc_for_span(prop.span)
                    .map(MarkupContent::markdown);
                self.push_item(
                    format!("prop:{}", prop.name),
                    CompletionItem {
                        detail: Some(self.ctx.display_ty(&prop.ty)),
                        documentation: doc,
                        ..CompletionItem::named(&prop.name, CompletionItemKind::Property, "0")
                    },
                );
            }
            if let Some(st) = visible_synthesized_copy(self.ctx, receiver_ty, self.mod_id) {
                let op = MemberwiseOp::Copy;
                let sig = struct_memberwise_params(self.ctx, st, self.mod_id, op).label;
                self.push_item(
                    "fn:copy".to_string(),
                    CompletionItem {
                        label: "copy(...)".to_string(),
                        detail: Some(sig),
                        documentation: Some(MarkupContent::markdown(
                            "Synthesized copy constructor. Omitted fields retain their values.",
                        )),
                        ..CompletionItem::named("copy", CompletionItemKind::Method, "1")
                    },
                );
            }
        }

        // 4. Inherent instance methods, O(1)-indexed trait conformances, and built-in methods.
        for (source, sig) in
            instance_methods_on_ty(self.snap, self.mod_id, self.in_test, receiver_ty, true)
        {
            // `drop` runs at the final release and is never called.
            if source == MethodSource::Conformance(WellKnown::Drop.def_id()) {
                continue;
            }
            let group = match source {
                MethodSource::Inherent | MethodSource::Builtin => "1",
                MethodSource::Conformance(_) => "2",
            };
            self.push_func_sig(sig, CompletionItemKind::Method, group);
        }
    }

    fn collect_module_members(&mut self, target_mod: ModuleId) {
        let Some(scope) = self.ctx.modules.get(&target_mod) else {
            return;
        };
        let same_mod = target_mod == self.mod_id;

        for ids in scope.funcs_by_base.values() {
            for &def_id in ids {
                if let Some(sig) = self.ctx.funcs.get(&def_id)
                    && (same_mod || sig.vis.is_pub())
                {
                    self.push_func_sig(sig, CompletionItemKind::Function, "0");
                }
            }
        }

        for (name, &def_id) in &scope.values {
            if let Some(ml) = self.ctx.module_lets.get(&def_id)
                && (same_mod || ml.vis.is_pub())
            {
                let doc = self.snap.doc_for_span(ml.span).map(MarkupContent::markdown);
                self.push_item(
                    format!("val:{name}"),
                    CompletionItem {
                        detail: Some(self.ctx.display_ty(&ml.ty)),
                        documentation: doc,
                        ..CompletionItem::named(name, CompletionItemKind::Constant, "0")
                    },
                );
            }
        }

        for (name, &def_id) in &scope.types {
            let Some(info) = self.snap.def_by_id(def_id) else {
                continue;
            };
            if !same_mod && !info.vis.is_pub() {
                continue;
            }
            let (kind, _) = type_kind(self.ctx, def_id);
            let doc = self
                .snap
                .doc_for_span(info.span)
                .or_else(|| self.snap.external_def_docs.get(&def_id).map(String::as_str))
                .or_else(|| native_doc_for_def(self.ctx, def_id))
                .map(MarkupContent::markdown);
            self.push_item(
                format!("type:{name}"),
                CompletionItem {
                    detail: Some(format!("{}.{}", scope.name, name)),
                    documentation: doc,
                    ..CompletionItem::named(name, kind, "1")
                },
            );
        }
    }

    fn collect_static_type_members(&mut self, type_def: DefId) {
        if let Some((enum_name, cases)) = enum_cases_for_type(self.snap, type_def) {
            for case in cases {
                let detail = format_enum_case_detail(self.ctx, enum_name, case);
                let label = if case.payload.is_empty() {
                    case.name.clone()
                } else {
                    format!("{}(...)", case.name)
                };
                self.push_item(
                    format!("case:{}", case.name),
                    CompletionItem {
                        label,
                        detail: Some(detail),
                        documentation: self
                            .snap
                            .doc_for_span(case.span)
                            .or_else(|| native_doc_for_enum_case(enum_name, &case.name))
                            .map(MarkupContent::markdown),
                        ..CompletionItem::named(&case.name, CompletionItemKind::EnumMember, "0")
                    },
                );
            }
        }

        for id in self.ctx.static_lets.get(&type_def).into_iter().flatten() {
            if let Some(ml) = self.ctx.module_lets.get(id)
                && is_visible_from(ml.vis, ml.module_id, self.mod_id)
            {
                let doc = self.snap.doc_for_span(ml.span).map(MarkupContent::markdown);
                self.push_item(
                    format!("val:{}", ml.name),
                    CompletionItem {
                        detail: Some(self.ctx.display_ty(&ml.ty)),
                        documentation: doc,
                        ..CompletionItem::named(&ml.name, CompletionItemKind::Constant, "0")
                    },
                );
            }
        }

        for sig in static_inherent_methods(self.snap, self.mod_id, type_def) {
            self.push_func_sig(sig, CompletionItemKind::Method, "1");
        }
    }

    fn collect_static_primitive_members(&mut self, ident: &str) {
        for sig in static_primitive_methods(self.snap, ident) {
            self.push_func_sig(sig, CompletionItemKind::Method, "1");
        }
    }
}

fn complete_dot_member(
    query: &ReceiverQuery<'_>,
    in_test: bool,
    site: &DotSite<'_>,
    prefix: &str,
) -> Vec<CompletionItem> {
    let (snap, mod_id, file_id) = (query.snap, query.mod_id, query.file_id);
    let dot_offset = site.offset;
    let mut collector = DotCollector::new(snap, mod_id, in_test, prefix);

    // 1. A type or a module before the dot: `stats.Accumulator.`, `io.`, `File.`, `String.`.
    let candidates =
        dot_receiver_candidates(snap, file_id, mod_id, in_test, &site.path, dot_offset);
    for candidate in &candidates {
        match *candidate {
            DotReceiver::Type(def) => collector.collect_static_type_members(def),
            DotReceiver::Module(module) => collector.collect_module_members(module),
            DotReceiver::Primitive(name) => collector.collect_static_primitive_members(name),
        }
        if !collector.items.is_empty() {
            sort_completion_items(&mut collector.items);
            return collector.items;
        }
    }

    // 2. Type properties are constants, not methods on an integer value.
    let simple_recv_ident = site.path.last().copied();
    let integer = candidates.iter().find_map(|candidate| match *candidate {
        DotReceiver::Type(def) => Some(snap.ctx.integer_alias(def)),
        DotReceiver::Primitive(name) => Some(IntKind::from_name(name)),
        DotReceiver::Module(_) => None,
    });
    if !site.is_optional_chain
        && let Some(kind) = integer.flatten()
        && let Some(ident) = simple_recv_ident
        && !names_a_value(snap, file_id, mod_id, ident, dot_offset)
    {
        for (name, value) in kind.limits() {
            collector.push_item(
                format!("limit:{name}"),
                CompletionItem {
                    label: name.into(),
                    kind: Some(CompletionItemKind::Property as u8),
                    detail: Some(format!("{kind} = {value}")),
                    documentation: None,
                    sort_text: None,
                    filter_text: None,
                    insert_text: Some(name.into()),
                    insert_text_format: None,
                },
            );
        }
        sort_completion_items(&mut collector.items);
        return collector.items;
    }

    // 3. Resolve receiver expression `Ty` (current HIR -> patched-source HIR -> local/param lookup).
    if let Some(raw_ty) = resolve_receiver_ty(
        query,
        dot_offset,
        simple_recv_ident,
        ReceiverPatchMode::DotPrefix {
            prefix_len: prefix.len(),
        },
    ) {
        let effective_ty = unwrap_optional_chain_ty(raw_ty, site.is_optional_chain);
        collector.collect_type_members(&effective_ty, simple_recv_ident == Some("self"));
        let at = BytePos::new(dot_offset as u32);
        for sig in super::bound_methods(snap, &effective_ty, file_id, at) {
            collector.push_func_sig(sig, CompletionItemKind::Method, "2");
        }
        for sig in super::range_methods(snap, mod_id, &effective_ty, file_id, at, in_test) {
            collector.push_func_sig(&sig, CompletionItemKind::Method, "2");
        }
    }

    sort_completion_items(&mut collector.items);
    collector.items
}

fn complete_import_module(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    prefix: &str,
) -> Vec<CompletionItem> {
    let prefix_lower = prefix.to_ascii_lowercase();
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    let matches = |name: &str| {
        prefix_lower.is_empty() || name.to_ascii_lowercase().starts_with(&prefix_lower)
    };

    // 1. All built-in / embedded standard library modules.
    for &(std_mod, _) in STDLIB_MODULES {
        if matches(std_mod) && seen.insert(std_mod.to_string()) {
            items.push(CompletionItem {
                detail: Some("standard library module".to_string()),
                ..CompletionItem::named(std_mod, CompletionItemKind::Module, "0")
            });
        }
    }

    // 2. Package modules, local dependencies, and `[rust.*]` FFI modules known to `SemaContext`.
    for (name, &mid) in &snap.ctx.module_by_name {
        if mid == mod_id || mid == ModuleId::PRELUDE || name == "__standalone__" {
            continue;
        }
        if !matches(name) || !seen.insert(name.clone()) {
            continue;
        }
        let is_rust = snap.external_module_locations.contains_key(&mid);
        let detail = if is_rust {
            "Rust FFI module"
        } else {
            "package module"
        };
        let sort_group = if is_rust { "1" } else { "2" };
        let insert_text = if let Some(dot_pos) = prefix.rfind('.') {
            name.get(dot_pos + 1..).unwrap_or(name).to_string()
        } else {
            name.clone()
        };
        items.push(CompletionItem {
            label: name.clone(),
            kind: Some(CompletionItemKind::Module as u8),
            detail: Some(detail.to_string()),
            documentation: None,
            sort_text: Some(format!("{sort_group}_{name}")),
            filter_text: Some(name.clone()),
            insert_text: Some(insert_text),
            insert_text_format: None,
        });
    }

    sort_completion_items(&mut items);
    items
}

fn complete_leading_dot(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    prefix: &str,
    in_test: bool,
) -> Vec<CompletionItem> {
    let prefix_lower = prefix.to_ascii_lowercase();
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    // Prelude cases first (`.ok`, `.err`, `.some`, `.none`, `.nfc`, `.missing`, `.present`, ...).
    for (en, well_known) in leading_dot_enums(snap, mod_id, in_test) {
        let rank = if well_known { "0" } else { "1" };
        for case in &en.cases {
            if !case.name.to_ascii_lowercase().starts_with(&prefix_lower)
                || !seen.insert(format!("{}.{}", en.name, case.name))
            {
                continue;
            }
            let label = if case.payload.is_empty() {
                case.name.clone()
            } else {
                format!("{}(...)", case.name)
            };
            items.push(CompletionItem {
                label,
                detail: Some(format_enum_case_detail(&snap.ctx, &en.name, case)),
                documentation: snap.doc_for_span(case.span).map(MarkupContent::markdown),
                ..CompletionItem::named(&case.name, CompletionItemKind::EnumMember, rank)
            });
        }
    }

    sort_completion_items(&mut items);
    items
}

fn complete_identifiers(
    snap: &AnalysisSnapshot,
    last_good: Option<&AnalysisSnapshot>,
    file_id: Option<FileId>,
    mod_id: ModuleId,
    pos: BytePos,
    prefix: &str,
    in_test: bool,
) -> Vec<CompletionItem> {
    let prefix_lower = prefix.to_ascii_lowercase();
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    let matches = |name: &str| {
        prefix_lower.is_empty() || name.to_ascii_lowercase().starts_with(&prefix_lower)
    };

    // 1. In-scope locals and parameters (current snapshot + last_good fallback).
    if let Some(fid) = file_id {
        if let Some(func) = find_enclosing_function(snap, fid, pos) {
            for local in &func.locals {
                if !local.is_temporary
                    && matches(&local.name)
                    && seen.insert(format!("local:{}", local.name))
                {
                    items.push(CompletionItem {
                        detail: Some(snap.ctx.display_ty(&local.ty)),
                        ..CompletionItem::named(&local.name, CompletionItemKind::Variable, "0")
                    });
                }
            }
        } else if let Some(lg) = last_good
            && let Some(uri) = snap.uri_for_file(fid)
            && let Some(lg_fid) = lg.file_id_for_uri(uri)
            && let Some(func) = find_enclosing_function(lg, lg_fid, pos)
        {
            for local in &func.locals {
                if !local.is_temporary
                    && matches(&local.name)
                    && seen.insert(format!("local:{}", local.name))
                {
                    items.push(CompletionItem {
                        detail: Some(lg.ctx.display_ty(&local.ty)),
                        ..CompletionItem::named(&local.name, CompletionItemKind::Variable, "0")
                    });
                }
            }
        }
    }

    // 2. Local declarations, the prelude and public names in visible standard modules.
    let scope = snap.ctx.modules.get(&mod_id);
    let visible = |def_id| {
        snap.def_by_id(def_id)
            .is_some_and(|d| is_visible_from(d.vis, d.module_id, mod_id))
    };
    let standard_imports = scope
        .into_iter()
        .flat_map(|scope| &scope.names(in_test).imports)
        .filter(|id| {
            snap.ctx
                .modules
                .get(id)
                .is_some_and(|m| m.package_id == finch_sema::PackageId::STD)
        });
    for target_mod in [mod_id, ModuleId::PRELUDE]
        .into_iter()
        .chain(standard_imports.copied())
    {
        let Some(scope) = snap.ctx.modules.get(&target_mod) else {
            continue;
        };
        let scope = scope.names(in_test);
        let sort_group = if target_mod == mod_id { "1" } else { "2" };

        for ids in scope.funcs_by_base.values() {
            for &def_id in ids {
                if let Some(sig) = snap.ctx.funcs.get(&def_id)
                    && visible(def_id)
                {
                    if !matches(&sig.name) {
                        continue;
                    }
                    let key = format!("fn:{}", sig.callable_key.selector_string());
                    if seen.insert(key) {
                        let label = format_completion_callable_label(sig);
                        let doc = snap
                            .doc_for_span(sig.span)
                            .or_else(|| native_doc_for_def(&snap.ctx, def_id))
                            .map(MarkupContent::markdown);
                        items.push(CompletionItem {
                            label,
                            detail: Some(format_func_sig(&snap.ctx, sig)),
                            documentation: doc,
                            ..CompletionItem::named(
                                &sig.name,
                                CompletionItemKind::Function,
                                sort_group,
                            )
                        });
                    }
                }
            }
        }

        for (name, &def_id) in &scope.values {
            if !matches(name) || !visible(def_id) {
                continue;
            }
            if let Some(ml) = snap.ctx.module_lets.get(&def_id)
                && seen.insert(format!("val:{name}"))
            {
                items.push(CompletionItem {
                    detail: Some(snap.ctx.display_ty(&ml.ty)),
                    documentation: snap.doc_for_span(ml.span).map(MarkupContent::markdown),
                    ..CompletionItem::named(name, CompletionItemKind::Constant, sort_group)
                });
            }
        }

        for (name, &def_id) in &scope.types {
            if !matches(name) || !visible(def_id) {
                continue;
            }
            if seen.insert(format!("type:{name}")) {
                let (kind, label) = type_kind(&snap.ctx, def_id);
                let doc = snap
                    .def_by_id(def_id)
                    .and_then(|d| snap.doc_for_span(d.span))
                    .or_else(|| native_doc_for_def(&snap.ctx, def_id))
                    .map(MarkupContent::markdown);
                items.push(CompletionItem {
                    detail: Some(label.to_string()),
                    documentation: doc,
                    ..CompletionItem::named(name, kind, sort_group)
                });
            }
        }
    }

    // 3. Built-in primitive & container types.
    for prim in [
        "Int",
        "UInt",
        "Int8",
        "Int16",
        "Int32",
        "Int64",
        "UInt8",
        "UInt16",
        "UInt32",
        "UInt64",
        "Float64",
        "Bool",
        "String",
        "Void",
        "Array",
        "Dictionary",
        "Set",
    ] {
        if matches(prim) && seen.insert(format!("type:{prim}")) {
            items.push(CompletionItem {
                detail: Some("built-in type".to_string()),
                ..CompletionItem::named(prim, CompletionItemKind::Struct, "2")
            });
        }
    }

    // 4. Avoid suggesting a test-only import as a production dependency.
    for &(std_mod, _) in STDLIB_MODULES {
        if !in_test
            && scope.is_some_and(|scope| {
                scope.test_import_spans.contains_key(std_mod)
                    && !scope.names(false).imported_names.contains_key(std_mod)
            })
        {
            continue;
        }
        if matches(std_mod) && seen.insert(format!("mod:{std_mod}")) {
            items.push(CompletionItem {
                detail: Some("standard library module".to_string()),
                ..CompletionItem::named(std_mod, CompletionItemKind::Module, "3")
            });
        }
    }
    if let Some(scope) = snap.ctx.modules.get(&mod_id) {
        for imp_name in scope.names(in_test).imported_names.keys() {
            if matches(imp_name) && seen.insert(format!("mod:{imp_name}")) {
                items.push(CompletionItem {
                    detail: Some("imported module".to_string()),
                    ..CompletionItem::named(imp_name, CompletionItemKind::Module, "3")
                });
            }
        }
    }

    // 5. Reserved and contextual keywords.
    for kw in keyword_completions() {
        if matches(kw) && seen.insert(format!("kw:{kw}")) {
            items.push(CompletionItem {
                detail: Some("keyword".to_string()),
                ..CompletionItem::named(kw, CompletionItemKind::Keyword, "4")
            });
        }
    }

    sort_completion_items(&mut items);
    items
}

fn format_completion_callable_label(sig: &FuncSig) -> String {
    if sig.callable_key.is_property {
        sig.name.clone()
    } else if sig.params.is_empty() {
        format!("{}()", sig.name)
    } else {
        let labels: Vec<String> = sig
            .params
            .iter()
            .map(|p| match &p.ext_label {
                Some(l) => format!("{l}:"),
                None => "_:".to_string(),
            })
            .collect();
        format!("{}({})", sig.name, labels.join(""))
    }
}

fn format_enum_case_detail(
    ctx: &SemaContext,
    enum_name: &str,
    case: &finch_sema::collect::EnumCaseInfo,
) -> String {
    if case.payload.is_empty() {
        enum_name.to_string()
    } else {
        let ps: Vec<String> = super::case_parameters(ctx, case);
        format!("({}) -> {enum_name}", ps.join(", "))
    }
}

/// The icon and the word for a type, from the kind that sema recorded for it.
fn type_kind(ctx: &SemaContext, def_id: DefId) -> (CompletionItemKind, &'static str) {
    match ctx.defs.get(&def_id).map(|def| def.kind) {
        Some(DefKind::Struct) => (CompletionItemKind::Struct, "struct"),
        Some(DefKind::Class) if ctx.classes.get(&def_id).is_some_and(|cl| cl.is_actor) => {
            (CompletionItemKind::Class, "actor")
        }
        Some(DefKind::Class) => (CompletionItemKind::Class, "class"),
        Some(DefKind::Enum) => (CompletionItemKind::Enum, "enum"),
        Some(DefKind::Trait) => (CompletionItemKind::Interface, "trait"),
        Some(DefKind::TypeAlias) => (CompletionItemKind::Struct, "typealias"),
        _ => (CompletionItemKind::Struct, "type"),
    }
}

fn sort_completion_items(items: &mut [CompletionItem]) {
    items.sort_by(|a, b| {
        let sa = a.sort_text.as_deref().unwrap_or(&a.label);
        let sb = b.sort_text.as_deref().unwrap_or(&b.label);
        sa.cmp(sb).then(a.label.cmp(&b.label))
    });
}
