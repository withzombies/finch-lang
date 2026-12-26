//! Context-aware `textDocument/completion`:
//! 1. Dot-member completion (`receiver.`) with incomplete-source recovery
//! 2. Leading-dot enum case completion (`.`)
//! 3. Identifier, prelude, stdlib module, and Finch keyword completion.

use std::collections::HashSet;

use finch_diagnostics::{BytePos, FileId};
use finch_sema::collect::{EnumInfo, FuncSig, SemaContext};
use finch_sema::{DefId, IntKind, ModuleId, Ty, WellKnown};

use crate::analysis::member_lookup::{
    MethodSource, ReceiverPatchMode, ReceiverQuery, enum_cases_for_type, has_receiver_before_dot,
    instance_methods_on_ty, preceding_dot_ident_before_recv, resolve_receiver_ty,
    static_inherent_methods, static_primitive_methods, trailing_ident_before,
    unwrap_optional_chain_ty, visible_synthesized_copy,
};
use crate::analysis::{
    STDLIB_MODULES, builtin_properties_for_ty, find_enclosing_function, find_innermost_expr,
    format_func_sig, format_struct_copy_sig, in_test_body, is_ident_continue, is_visible_from,
    keyword_completions, lookup_ident_ty, native_doc_for_def, native_doc_for_enum_case,
    resolve_module_qualifier, resolve_qualified_def, resolve_visible_type,
};
use crate::position::utf16_pos_to_byte_offset_str;
use crate::protocol::{
    CompletionItem, CompletionItemKind, CompletionList, MarkupContent, Position,
};
use crate::workspace::{AnalysisSnapshot, Workspace};

/// Classification of the completion trigger context at the cursor.
#[derive(Debug, Clone)]
enum CompletionTrigger {
    /// Module-name completion inside an `import <prefix>` declaration.
    ImportModule { prefix: String },
    /// Dot member access (`receiver.` or `receiver?.` or `receiver.prefix`).
    DotMember {
        dot_offset: usize,
        is_optional_chain: bool,
        prefix: String,
    },
    /// Leading-dot enum shorthand (`.` or `.prefix`).
    LeadingDot { prefix: String },
    /// General identifier / type / keyword completion.
    Identifier { prefix: String },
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
    let trigger = classify_trigger(&text, cursor_byte);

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
    let items = match trigger {
        CompletionTrigger::ImportModule { prefix } => {
            complete_import_module(&snap, mod_id, &prefix)
        }
        CompletionTrigger::DotMember {
            dot_offset,
            is_optional_chain,
            prefix,
        } => {
            let dctx = DotContext {
                workspace,
                snap: &snap,
                last_good: last_good.as_deref(),
                uri,
                text: &text,
                file_id,
                mod_id,
                in_test,
            };
            complete_dot_member(&dctx, dot_offset, is_optional_chain, &prefix)
        }
        CompletionTrigger::LeadingDot { prefix } => {
            complete_leading_dot(&snap, mod_id, &prefix, in_test)
        }
        CompletionTrigger::Identifier { prefix } => complete_identifiers(
            &snap,
            last_good.as_deref(),
            file_id,
            mod_id,
            BytePos::new(cursor_byte as u32),
            &prefix,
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

fn classify_trigger(text: &str, cursor_byte: usize) -> CompletionTrigger {
    let before = text.get(..cursor_byte).unwrap_or("");

    // Check for `import <module_prefix>` on the current line before dot-member logic so
    // dotted module imports like `import pkg.` offer module-name completions cleanly.
    let line_start = before.rfind('\n').map_or(0, |i| i + 1);
    let current_line = before.get(line_start..).unwrap_or("");
    let trimmed_line = current_line.trim_start_matches([' ', '\t']);
    let import_line = trimmed_line
        .strip_prefix("@Test")
        .filter(|rest| rest.starts_with([' ', '\t']))
        .map_or(trimmed_line, str::trim_start);
    if let Some(after_kw) = import_line.strip_prefix("import")
        && after_kw
            .as_bytes()
            .first()
            .is_some_and(|b| matches!(b, b' ' | b'\t'))
    {
        let raw_prefix = after_kw.trim_start_matches([' ', '\t']);
        if raw_prefix
            .bytes()
            .all(|b| is_ident_continue(b) || b == b'.')
        {
            return CompletionTrigger::ImportModule {
                prefix: raw_prefix.to_string(),
            };
        }
    }

    let bytes = before.as_bytes();

    // Peel off any partial identifier right before the cursor.
    let mut prefix_start = bytes.len();
    while prefix_start > 0 && is_ident_continue(bytes[prefix_start - 1]) {
        prefix_start -= 1;
    }
    let prefix = before.get(prefix_start..).unwrap_or("").to_string();

    // Check if there is a `.` directly before `prefix` (skipping optional spaces on same line).
    let mut scan = prefix_start;
    while scan > 0 && matches!(bytes[scan - 1], b' ' | b'\t') {
        scan -= 1;
    }

    if scan > 0 && bytes[scan - 1] == b'.' {
        let dot_offset = scan - 1;
        // Skip `..` range operators (`..<`, `...`).
        if dot_offset > 0 && bytes[dot_offset - 1] == b'.' {
            return CompletionTrigger::Identifier { prefix };
        }
        // Check for optional chaining `?.`
        let (is_optional_chain, receiver_end) = if dot_offset > 0 && bytes[dot_offset - 1] == b'?' {
            (true, dot_offset - 1)
        } else {
            (false, dot_offset)
        };

        // Determine if there is a receiver expression immediately before the dot.
        if has_receiver_before_dot(before, receiver_end) {
            return CompletionTrigger::DotMember {
                dot_offset: receiver_end,
                is_optional_chain,
                prefix,
            };
        }
        return CompletionTrigger::LeadingDot { prefix };
    }

    CompletionTrigger::Identifier { prefix }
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
                let sig = format_struct_copy_sig(self.ctx, st, self.mod_id);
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
            if source == MethodSource::Conformance && sig.name == "drop" {
                continue;
            }
            let group = match source {
                MethodSource::Inherent | MethodSource::Builtin => "1",
                MethodSource::Conformance => "2",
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
            let kind = def_completion_kind(self.ctx, def_id);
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

struct DotContext<'a> {
    workspace: &'a Workspace,
    snap: &'a AnalysisSnapshot,
    last_good: Option<&'a AnalysisSnapshot>,
    uri: &'a str,
    text: &'a str,
    file_id: Option<FileId>,
    mod_id: ModuleId,
    in_test: bool,
}

fn complete_dot_member(
    dctx: &DotContext<'_>,
    dot_offset: usize,
    is_optional_chain: bool,
    prefix: &str,
) -> Vec<CompletionItem> {
    let mut collector = DotCollector::new(dctx.snap, dctx.mod_id, dctx.in_test, prefix);

    // Extract simple trailing identifier immediately before the dot, if any.
    let simple_recv_ident = trailing_ident_before(dctx.text, dot_offset);

    // 1. Qualified type qualifier (`mod.Type.`, e.g., `stats.Accumulator.`).
    if let Some(ident) = simple_recv_ident.as_deref() {
        if let Some(qual_mod) = preceding_dot_ident_before_recv(dctx.text, dot_offset, ident.len())
            && let Some(type_def) =
                resolve_qualified_def(&dctx.snap.ctx, dctx.mod_id, qual_mod, ident, dctx.in_test)
        {
            collector.collect_static_type_members(type_def);
            if !collector.items.is_empty() {
                sort_completion_items(&mut collector.items);
                return collector.items;
            }
        }
        // 2. Module qualifier (`io.`, `tasks.`, `sync.`, `streams.`, `json.`, imported user/Rust module).
        if let Some(target_mod) =
            resolve_module_qualifier(&dctx.snap.ctx, dctx.mod_id, ident, dctx.in_test)
        {
            collector.collect_module_members(target_mod);
            if !collector.items.is_empty() {
                sort_completion_items(&mut collector.items);
                return collector.items;
            }
        }
        // 3. Type qualifier (`File.`, `Listener.`, `Socket.`, `Result.`, `String.`, `Float64.`, `Set.`).
        if let Some(type_def) =
            resolve_visible_type(&dctx.snap.ctx, dctx.mod_id, ident, dctx.in_test)
        {
            collector.collect_static_type_members(type_def);
            if !collector.items.is_empty() {
                sort_completion_items(&mut collector.items);
                return collector.items;
            }
        }
        if !dctx.file_id.is_some_and(|fid| {
            lookup_ident_ty(
                dctx.snap,
                fid,
                dctx.mod_id,
                BytePos::new(dot_offset.saturating_sub(1) as u32),
                ident,
            )
            .is_some()
        }) {
            collector.collect_static_primitive_members(ident);
            if !collector.items.is_empty() {
                sort_completion_items(&mut collector.items);
                return collector.items;
            }
        }
    }

    // 4. Type properties are constants, not methods on an integer value.
    if !is_optional_chain
        && let Some(ident) = simple_recv_ident.as_deref()
        && let Some(kind) = {
            let ctx = &dctx.snap.ctx;
            if let Some(module) =
                preceding_dot_ident_before_recv(dctx.text, dot_offset, ident.len())
            {
                resolve_qualified_def(ctx, dctx.mod_id, module, ident, dctx.in_test)
                    .and_then(|id| ctx.integer_alias(id))
            } else if let Some(id) = resolve_visible_type(ctx, dctx.mod_id, ident, dctx.in_test) {
                ctx.integer_alias(id)
            } else {
                IntKind::from_name(ident)
            }
        }
        && !dctx.file_id.is_some_and(|fid| {
            lookup_ident_ty(
                dctx.snap,
                fid,
                dctx.mod_id,
                BytePos::new(dot_offset.saturating_sub(1) as u32),
                ident,
            )
            .is_some()
        })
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

    // 5. Resolve receiver expression `Ty` (current HIR -> patched-source HIR -> local/param lookup).
    let query = ReceiverQuery {
        workspace: dctx.workspace,
        snap: dctx.snap,
        last_good: dctx.last_good,
        uri: dctx.uri,
        text: dctx.text,
        file_id: dctx.file_id,
        mod_id: dctx.mod_id,
    };
    if let Some(raw_ty) = resolve_receiver_ty(
        &query,
        dot_offset,
        simple_recv_ident.as_deref(),
        ReceiverPatchMode::DotPrefix {
            prefix_len: prefix.len(),
        },
    ) {
        let effective_ty = unwrap_optional_chain_ty(raw_ty, is_optional_chain);
        collector.collect_type_members(&effective_ty, simple_recv_ident.as_deref() == Some("self"));
        for sig in super::bound_methods(
            dctx.snap,
            &effective_ty,
            dctx.file_id,
            BytePos::new(dot_offset as u32),
        ) {
            collector.push_func_sig(sig, CompletionItemKind::Method, "2");
        }
        for sig in super::range_methods(
            dctx.snap,
            dctx.mod_id,
            &effective_ty,
            dctx.file_id,
            BytePos::new(dot_offset as u32),
            dctx.in_test,
        ) {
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

    let mut add = |en: &EnumInfo, rank: &str| {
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
    };

    // 1. High-priority prelude enum cases (`.ok`, `.err`, `.some`, `.none`, `.nfc`, `.missing`, `.present`, etc.).
    let well_known_enums = [
        WellKnown::Result,
        WellKnown::Optional,
        WellKnown::NormalizationForm,
        WellKnown::Field,
        WellKnown::Ordering,
    ];
    for wk in well_known_enums {
        if let Some(en) = snap.ctx.enums.get(&wk.def_id()) {
            add(en, "0");
        }
    }

    // 2. Visible user enum cases from current module and imported modules.
    let mut visible_mods = vec![mod_id];
    if let Some(scope) = snap.ctx.modules.get(&mod_id) {
        visible_mods.extend(scope.names(in_test).imports.iter().copied());
    }
    for mid in visible_mods {
        let Some(scope) = snap.ctx.modules.get(&mid) else {
            continue;
        };
        let same_mod = mid == mod_id;
        for &def_id in scope.names(in_test).types.values() {
            let Some(en) = snap.ctx.enums.get(&def_id) else {
                continue;
            };
            if !same_mod && !en.vis.is_pub() {
                continue;
            }
            add(en, "1");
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
                let kind = def_completion_kind(&snap.ctx, def_id);
                let doc = snap
                    .def_by_id(def_id)
                    .and_then(|d| snap.doc_for_span(d.span))
                    .or_else(|| native_doc_for_def(&snap.ctx, def_id))
                    .map(MarkupContent::markdown);
                items.push(CompletionItem {
                    detail: Some(type_kind_label(&snap.ctx, def_id).to_string()),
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

fn def_completion_kind(ctx: &SemaContext, def_id: DefId) -> CompletionItemKind {
    if ctx.structs.contains_key(&def_id) {
        CompletionItemKind::Struct
    } else if ctx.classes.contains_key(&def_id) {
        CompletionItemKind::Class
    } else if ctx.enums.contains_key(&def_id) {
        CompletionItemKind::Enum
    } else if ctx.traits.contains_key(&def_id) {
        CompletionItemKind::Interface
    } else {
        CompletionItemKind::Struct
    }
}

fn type_kind_label(ctx: &SemaContext, def_id: DefId) -> &'static str {
    if ctx.structs.contains_key(&def_id) {
        "struct"
    } else if let Some(cl) = ctx.classes.get(&def_id) {
        if cl.is_actor { "actor" } else { "class" }
    } else if ctx.enums.contains_key(&def_id) {
        "enum"
    } else if ctx.traits.contains_key(&def_id) {
        "trait"
    } else if ctx.type_aliases.contains_key(&def_id) {
        "typealias"
    } else {
        "type"
    }
}

fn sort_completion_items(items: &mut [CompletionItem]) {
    items.sort_by(|a, b| {
        let sa = a.sort_text.as_deref().unwrap_or(&a.label);
        let sb = b.sort_text.as_deref().unwrap_or(&b.label);
        sa.cmp(sb).then(a.label.cmp(&b.label))
    });
}
