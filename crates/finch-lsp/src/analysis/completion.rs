//! Context-aware `textDocument/completion`:
//! 1. Dot-member completion (`receiver.`) with incomplete-source recovery
//! 2. Leading-dot enum case completion (`.`)
//! 3. Identifier, prelude, stdlib module, and Finch keyword completion.

use std::collections::HashSet;

use finch_diagnostics::{BytePos, FileId};
use finch_sema::collect::{FuncSig, SemaContext};
use finch_sema::{DefId, IntKind, ModuleId, Ty, WellKnown};

use crate::analysis::{
    FINCH_KEYWORDS, STDLIB_MODULES, builtin_method_key, builtin_properties_for_ty,
    find_enclosing_function, find_innermost_expr, format_func_sig, format_struct_copy_sig,
    in_test_body, is_ident_continue, is_visible_from, resolve_module_qualifier,
    resolve_qualified_def, resolve_visible_type, well_known_doc,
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
        let mut recv_scan = receiver_end;
        while recv_scan > 0 && matches!(bytes[recv_scan - 1], b' ' | b'\t') {
            recv_scan -= 1;
        }
        if recv_scan > 0 {
            let prev_byte = bytes[recv_scan - 1];
            let has_receiver = is_ident_continue(prev_byte)
                || matches!(prev_byte, b')' | b']' | b'"' | b'?' | b'!');
            if has_receiver {
                return CompletionTrigger::DotMember {
                    dot_offset: receiver_end,
                    is_optional_chain,
                    prefix,
                };
            }
        }
        return CompletionTrigger::LeadingDot { prefix };
    }

    CompletionTrigger::Identifier { prefix }
}

struct DotCollector<'a> {
    ctx: &'a SemaContext,
    snap: &'a AnalysisSnapshot,
    mod_id: ModuleId,
    prefix_lower: String,
    seen: HashSet<String>,
    items: Vec<CompletionItem>,
}

impl<'a> DotCollector<'a> {
    fn new(snap: &'a AnalysisSnapshot, mod_id: ModuleId, prefix: &str) -> Self {
        Self {
            ctx: &snap.ctx,
            snap,
            mod_id,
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
            .or_else(|| WellKnown::from_def_id(sig.def_id).and_then(well_known_doc))
            .map(MarkupContent::markdown);
        let key = format!("fn:{}", sig.callable_key.selector_string());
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
                    label: prop_name.clone(),
                    kind: Some(CompletionItemKind::Property as u8),
                    detail: Some(prop_ty),
                    documentation: Some(MarkupContent::markdown(prop_doc)),
                    sort_text: Some(format!("0_{prop_name}")),
                    filter_text: Some(prop_name.clone()),
                    insert_text: Some(prop_name),
                    insert_text_format: None,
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
                        label: name.clone(),
                        kind: Some(CompletionItemKind::Field as u8),
                        detail: Some(self.ctx.display_ty(&tf.ty)),
                        documentation: None,
                        sort_text: Some(format!("0_{name}")),
                        filter_text: Some(name.clone()),
                        insert_text: Some(name),
                        insert_text_format: None,
                    },
                );
            }
        }

        // 3. Struct/Class stored fields, computed properties, synthesized `copy(...)`.
        if let Some(def_id) = receiver_ty.nominal_def() {
            if let Some(st) = self.ctx.structs.get(&def_id) {
                for f in &st.fields {
                    if !is_visible_from(f.vis, st.module_id, self.mod_id) {
                        continue;
                    }
                    let doc = self.snap.doc_for_span(f.span).map(MarkupContent::markdown);
                    self.push_item(
                        format!("field:{}", f.name),
                        CompletionItem {
                            label: f.name.clone(),
                            kind: Some(CompletionItemKind::Field as u8),
                            detail: Some(self.ctx.display_ty(&f.ty)),
                            documentation: doc,
                            sort_text: Some(format!("0_{}", f.name)),
                            filter_text: Some(f.name.clone()),
                            insert_text: Some(f.name.clone()),
                            insert_text_format: None,
                        },
                    );
                }
                for prop in &st.computed_props {
                    if !is_visible_from(prop.vis, st.module_id, self.mod_id) {
                        continue;
                    }
                    let doc = self
                        .snap
                        .doc_for_span(prop.span)
                        .map(MarkupContent::markdown);
                    self.push_item(
                        format!("prop:{}", prop.name),
                        CompletionItem {
                            label: prop.name.clone(),
                            kind: Some(CompletionItemKind::Property as u8),
                            detail: Some(self.ctx.display_ty(&prop.ty)),
                            documentation: doc,
                            sort_text: Some(format!("0_{}", prop.name)),
                            filter_text: Some(prop.name.clone()),
                            insert_text: Some(prop.name.clone()),
                            insert_text_format: None,
                        },
                    );
                }
                if let Some(ops) = &st.synthesized_ops
                    && is_visible_from(ops.vis, st.module_id, self.mod_id)
                {
                    let sig = format_struct_copy_sig(self.ctx, st, self.mod_id);
                    self.push_item(
                        "fn:copy".to_string(),
                        CompletionItem {
                            label: "copy(...)".to_string(),
                            kind: Some(CompletionItemKind::Method as u8),
                            detail: Some(sig),
                            documentation: Some(MarkupContent::markdown(
                                "Synthesized copy constructor. Omitted fields retain their values.",
                            )),
                            sort_text: Some("1_copy".to_string()),
                            filter_text: Some("copy".to_string()),
                            insert_text: Some("copy".to_string()),
                            insert_text_format: None,
                        },
                    );
                }
            } else if let Some(cl) = self.ctx.classes.get(&def_id) {
                for f in &cl.fields {
                    if (cl.is_actor && !is_self)
                        || !is_visible_from(f.vis, cl.module_id, self.mod_id)
                    {
                        continue;
                    }
                    let doc = self.snap.doc_for_span(f.span).map(MarkupContent::markdown);
                    self.push_item(
                        format!("field:{}", f.name),
                        CompletionItem {
                            label: f.name.clone(),
                            kind: Some(CompletionItemKind::Field as u8),
                            detail: Some(self.ctx.display_ty(&f.ty)),
                            documentation: doc,
                            sort_text: Some(format!("0_{}", f.name)),
                            filter_text: Some(f.name.clone()),
                            insert_text: Some(f.name.clone()),
                            insert_text_format: None,
                        },
                    );
                }
                for prop in &cl.computed_props {
                    if !is_visible_from(prop.vis, cl.module_id, self.mod_id) {
                        continue;
                    }
                    let doc = self
                        .snap
                        .doc_for_span(prop.span)
                        .map(MarkupContent::markdown);
                    self.push_item(
                        format!("prop:{}", prop.name),
                        CompletionItem {
                            label: prop.name.clone(),
                            kind: Some(CompletionItemKind::Property as u8),
                            detail: Some(self.ctx.display_ty(&prop.ty)),
                            documentation: doc,
                            sort_text: Some(format!("0_{}", prop.name)),
                            filter_text: Some(prop.name.clone()),
                            insert_text: Some(prop.name.clone()),
                            insert_text_format: None,
                        },
                    );
                }
            }

            // 4. Inherent instance methods on nominal type (user structs/classes/enums + stdlib opaques).
            if let Some(methods) = self.ctx.inherent_methods.get(&def_id) {
                for &m_id in methods {
                    if let Some(sig) = self.ctx.funcs.get(&m_id)
                        && !sig.is_static
                        && is_visible_from(sig.vis, sig.module_id, self.mod_id)
                    {
                        self.push_func_sig(sig, CompletionItemKind::Method, "1");
                    }
                }
            }

            // 5. Trait conformance methods implemented for this nominal type.
            for conf in &self.ctx.conformances {
                if conf.target_ty.nominal_def() == Some(def_id) {
                    for &m_id in conf.method_impls.values() {
                        if let Some(sig) = self.ctx.funcs.get(&m_id)
                            && !sig.is_static
                            && sig.name != "drop"
                        {
                            self.push_func_sig(sig, CompletionItemKind::Method, "2");
                        }
                    }
                }
            }
        }

        // 6. Built-in methods on primitive/container types (`String`, `Array`, `Dict`, `Set`, `Int`, `Result`, `Optional`).
        if let Some(key) = builtin_method_key(receiver_ty)
            && let Some(methods) = self.ctx.builtin_methods.get(key)
        {
            for &m_id in methods {
                if let Some(sig) = self.ctx.funcs.get(&m_id)
                    && !sig.is_static
                {
                    self.push_func_sig(sig, CompletionItemKind::Method, "1");
                }
            }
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
                        label: name.clone(),
                        kind: Some(CompletionItemKind::Constant as u8),
                        detail: Some(self.ctx.display_ty(&ml.ty)),
                        documentation: doc,
                        sort_text: Some(format!("0_{name}")),
                        filter_text: Some(name.clone()),
                        insert_text: Some(name.clone()),
                        insert_text_format: None,
                    },
                );
            }
        }

        for (name, &def_id) in &scope.types {
            let Some(info) = self.ctx.defs.get(&def_id) else {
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
                .or_else(|| WellKnown::from_def_id(def_id).and_then(well_known_doc))
                .map(MarkupContent::markdown);
            self.push_item(
                format!("type:{name}"),
                CompletionItem {
                    label: name.clone(),
                    kind: Some(kind as u8),
                    detail: Some(format!("{}.{}", scope.name, name)),
                    documentation: doc,
                    sort_text: Some(format!("1_{name}")),
                    filter_text: Some(name.clone()),
                    insert_text: Some(name.clone()),
                    insert_text_format: None,
                },
            );
        }
    }

    fn collect_static_type_members(&mut self, type_def: DefId) {
        if let Some(en) = self.ctx.enums.get(&type_def) {
            for case in &en.cases {
                let detail = format_enum_case_detail(self.ctx, &en.name, case);
                let label = if case.payload.is_empty() {
                    case.name.clone()
                } else {
                    format!("{}(...)", case.name)
                };
                self.push_item(
                    format!("case:{}", case.name),
                    CompletionItem {
                        label,
                        kind: Some(CompletionItemKind::EnumMember as u8),
                        detail: Some(detail),
                        documentation: self
                            .snap
                            .doc_for_span(case.span)
                            .map(MarkupContent::markdown),
                        sort_text: Some(format!("0_{}", case.name)),
                        filter_text: Some(case.name.clone()),
                        insert_text: Some(case.name.clone()),
                        insert_text_format: None,
                    },
                );
            }
        }

        if let Some(methods) = self.ctx.inherent_methods.get(&type_def) {
            for &m_id in methods {
                if let Some(sig) = self.ctx.funcs.get(&m_id)
                    && sig.is_static
                    && is_visible_from(sig.vis, sig.module_id, self.mod_id)
                {
                    self.push_func_sig(sig, CompletionItemKind::Method, "1");
                }
            }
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
    let mut collector = DotCollector::new(dctx.snap, dctx.mod_id, prefix);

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
        // 3. Type qualifier (`File.`, `Listener.`, `Socket.`, `Result.`, user enum/struct static methods).
        if let Some(type_def) =
            resolve_visible_type(&dctx.snap.ctx, dctx.mod_id, ident, dctx.in_test)
        {
            collector.collect_static_type_members(type_def);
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
            lookup_ident_ty_in_snapshot(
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
    if let Some(raw_ty) =
        resolve_receiver_ty(dctx, dot_offset, simple_recv_ident.as_deref(), prefix)
    {
        let effective_ty = if is_optional_chain {
            match raw_ty {
                Ty::Optional(inner) => *inner,
                other => other,
            }
        } else {
            raw_ty
        };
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

fn resolve_receiver_ty(
    dctx: &DotContext<'_>,
    dot_offset: usize,
    simple_ident: Option<&str>,
    prefix: &str,
) -> Option<Ty> {
    let probe_pos = super::receiver_end(dctx.text, dot_offset);

    // Strategy A: Current snapshot HIR at the receiver's end.
    if let Some(fid) = dctx.file_id
        && let Some(ty) = hir_ty_at_offset(dctx.snap, fid, probe_pos)
    {
        return Some(ty);
    }

    // Strategy B: Patch out the incomplete `.` (and `?.` + trailing partial ident) with spaces
    // so the expression before the dot parses and type-checks cleanly!
    if let Some(patched) = build_dot_patched_source(dctx.text, dot_offset, prefix.len())
        && let Some(patched_snap) = dctx.workspace.probe_with_patched_text(dctx.uri, patched)
        && let Some(fid) = patched_snap.file_id_for_uri(dctx.uri)
        && let Some(ty) = hir_ty_at_offset(&patched_snap, fid, probe_pos)
    {
        return Some(ty);
    }

    // Strategy C: Look up simple receiver identifier in current or `last_good` enclosing function / module.
    if let Some(ident) = simple_ident {
        if let Some(fid) = dctx.file_id
            && let Some(ty) =
                lookup_ident_ty_in_snapshot(dctx.snap, fid, dctx.mod_id, probe_pos, ident)
        {
            return Some(ty);
        }
        if let Some(lg) = dctx.last_good
            && let Some(lg_fid) = lg.file_id_for_uri(dctx.uri)
        {
            let lg_mod = lg.module_for_file(lg_fid).unwrap_or(lg.ctx.root_module);
            if let Some(ty) = lookup_ident_ty_in_snapshot(lg, lg_fid, lg_mod, probe_pos, ident) {
                return Some(ty);
            }
        }
    }

    None
}

fn hir_ty_at_offset(snap: &AnalysisSnapshot, file_id: FileId, pos: BytePos) -> Option<Ty> {
    let func = find_enclosing_function(snap, file_id, pos)?;
    let (expr, _locals) = find_innermost_expr(func, file_id, pos)?;
    if !expr.ty.is_error() && !expr.ty.contains_infer() {
        Some(expr.ty.clone())
    } else {
        None
    }
}

fn lookup_ident_ty_in_snapshot(
    snap: &AnalysisSnapshot,
    file_id: FileId,
    mod_id: ModuleId,
    pos: BytePos,
    ident: &str,
) -> Option<Ty> {
    if let Some(func) = find_enclosing_function(snap, file_id, pos) {
        if ident == "self"
            && let Some(owner) = &func.owner_ty
        {
            return Some(owner.clone());
        }
        if let Some(local) = func
            .locals
            .iter()
            .find(|l| !l.is_temporary && l.name == ident)
            && !local.ty.is_error()
            && !local.ty.contains_infer()
        {
            return Some(local.ty.clone());
        }
    }
    if let Some(scope) = snap.ctx.modules.get(&mod_id)
        && let Some(&ml_def) = scope.values.get(ident)
        && let Some(ml) = snap.ctx.module_lets.get(&ml_def)
        && !ml.ty.is_error()
        && !ml.ty.contains_infer()
    {
        return Some(ml.ty.clone());
    }
    None
}

fn build_dot_patched_source(text: &str, dot_offset: usize, prefix_len: usize) -> Option<String> {
    let bytes = text.as_bytes();
    let start = dot_offset;
    // Include `.` (or `?.`) and any trailing whitespace + partial identifier.
    if start < bytes.len() && bytes[start] == b'?' {
        // Optional chain `?.`: replace from `?` onward.
    } else if start < bytes.len() && bytes[start] == b'.' {
        // Regular `.`: replace from `.` onward.
    } else {
        return None;
    }

    let mut end = start;
    if end < bytes.len() && bytes[end] == b'?' {
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'.' {
        end += 1;
    }
    while end < bytes.len() && matches!(bytes[end], b' ' | b'\t') {
        end += 1;
    }
    end = (end + prefix_len).min(bytes.len());
    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return None;
    }

    // Replace `[start..end]` with equal-length spaces to preserve all earlier byte offsets!
    let mut patched = String::with_capacity(text.len());
    patched.push_str(text.get(..start)?);
    for _ in start..end {
        patched.push(' ');
    }
    patched.push_str(text.get(end..)?);
    Some(patched)
}

fn trailing_ident_before(text: &str, offset: usize) -> Option<String> {
    let before = text.get(..offset)?.trim_end_matches([' ', '\t']);
    let bytes = before.as_bytes();
    if bytes.is_empty() || !is_ident_continue(bytes[bytes.len() - 1]) {
        return None;
    }
    let mut start = bytes.len();
    while start > 0 && is_ident_continue(bytes[start - 1]) {
        start -= 1;
    }
    let ident = before.get(start..)?;
    let first = ident.chars().next()?;
    if first.is_ascii_alphabetic() || first == '_' {
        Some(ident.to_string())
    } else {
        None
    }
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
                label: std_mod.to_string(),
                kind: Some(CompletionItemKind::Module as u8),
                detail: Some("standard library module".to_string()),
                documentation: None,
                sort_text: Some(format!("0_{std_mod}")),
                filter_text: Some(std_mod.to_string()),
                insert_text: Some(std_mod.to_string()),
                insert_text_format: None,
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
            for case in &en.cases {
                if !prefix_lower.is_empty()
                    && !case.name.to_ascii_lowercase().starts_with(&prefix_lower)
                {
                    continue;
                }
                let key = format!("{}.{}", en.name, case.name);
                if seen.insert(key) {
                    let detail = format_enum_case_detail(&snap.ctx, &en.name, case);
                    let label = if case.payload.is_empty() {
                        case.name.clone()
                    } else {
                        format!("{}(...)", case.name)
                    };
                    items.push(CompletionItem {
                        label,
                        kind: Some(CompletionItemKind::EnumMember as u8),
                        detail: Some(detail),
                        documentation: None,
                        sort_text: Some(format!("0_{}", case.name)),
                        filter_text: Some(case.name.clone()),
                        insert_text: Some(case.name.clone()),
                        insert_text_format: None,
                    });
                }
            }
        }
    }

    // 2. Visible user enum cases from current module and imported modules.
    let mut visible_mods = vec![mod_id];
    if let Some(scope) = snap.ctx.modules.get(&mod_id) {
        visible_mods.extend(scope.imports.iter().copied());
        if in_test {
            visible_mods.extend(scope.test_imports.iter().copied());
        }
    }
    for mid in visible_mods {
        let Some(scope) = snap.ctx.modules.get(&mid) else {
            continue;
        };
        let same_mod = mid == mod_id;
        for &def_id in scope.types.values() {
            let Some(en) = snap.ctx.enums.get(&def_id) else {
                continue;
            };
            if !same_mod && !en.vis.is_pub() {
                continue;
            }
            for case in &en.cases {
                if !prefix_lower.is_empty()
                    && !case.name.to_ascii_lowercase().starts_with(&prefix_lower)
                {
                    continue;
                }
                let key = format!("{}.{}", en.name, case.name);
                if seen.insert(key) {
                    let detail = format_enum_case_detail(&snap.ctx, &en.name, case);
                    let label = if case.payload.is_empty() {
                        case.name.clone()
                    } else {
                        format!("{}(...)", case.name)
                    };
                    items.push(CompletionItem {
                        label,
                        kind: Some(CompletionItemKind::EnumMember as u8),
                        detail: Some(detail),
                        documentation: snap.doc_for_span(case.span).map(MarkupContent::markdown),
                        sort_text: Some(format!("1_{}", case.name)),
                        filter_text: Some(case.name.clone()),
                        insert_text: Some(case.name.clone()),
                        insert_text_format: None,
                    });
                }
            }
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
                        label: local.name.clone(),
                        kind: Some(CompletionItemKind::Variable as u8),
                        detail: Some(snap.ctx.display_ty(&local.ty)),
                        documentation: None,
                        sort_text: Some(format!("0_{}", local.name)),
                        filter_text: Some(local.name.clone()),
                        insert_text: Some(local.name.clone()),
                        insert_text_format: None,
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
                        label: local.name.clone(),
                        kind: Some(CompletionItemKind::Variable as u8),
                        detail: Some(lg.ctx.display_ty(&local.ty)),
                        documentation: None,
                        sort_text: Some(format!("0_{}", local.name)),
                        filter_text: Some(local.name.clone()),
                        insert_text: Some(local.name.clone()),
                        insert_text_format: None,
                    });
                }
            }
        }
    }

    // 2. Local declarations, the prelude and public names in visible standard modules.
    let scope = snap.ctx.modules.get(&mod_id);
    let visible = |def_id| {
        snap.ctx
            .defs
            .get(&def_id)
            .is_some_and(|d| is_visible_from(d.vis, d.module_id, mod_id))
    };
    let standard_imports = scope
        .into_iter()
        .flat_map(|scope| {
            scope
                .imports
                .iter()
                .chain(scope.test_imports.iter().filter(|_| in_test))
        })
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
                            .or_else(|| WellKnown::from_def_id(def_id).and_then(well_known_doc))
                            .map(MarkupContent::markdown);
                        items.push(CompletionItem {
                            label,
                            kind: Some(CompletionItemKind::Function as u8),
                            detail: Some(format_func_sig(&snap.ctx, sig)),
                            documentation: doc,
                            sort_text: Some(format!("{sort_group}_{}", sig.name)),
                            filter_text: Some(sig.name.clone()),
                            insert_text: Some(sig.name.clone()),
                            insert_text_format: None,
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
                    label: name.clone(),
                    kind: Some(CompletionItemKind::Constant as u8),
                    detail: Some(snap.ctx.display_ty(&ml.ty)),
                    documentation: snap.doc_for_span(ml.span).map(MarkupContent::markdown),
                    sort_text: Some(format!("{sort_group}_{name}")),
                    filter_text: Some(name.clone()),
                    insert_text: Some(name.clone()),
                    insert_text_format: None,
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
                    .ctx
                    .defs
                    .get(&def_id)
                    .and_then(|d| snap.doc_for_span(d.span))
                    .or_else(|| WellKnown::from_def_id(def_id).and_then(well_known_doc))
                    .map(MarkupContent::markdown);
                items.push(CompletionItem {
                    label: name.clone(),
                    kind: Some(kind as u8),
                    detail: Some(type_kind_label(&snap.ctx, def_id).to_string()),
                    documentation: doc,
                    sort_text: Some(format!("{sort_group}_{name}")),
                    filter_text: Some(name.clone()),
                    insert_text: Some(name.clone()),
                    insert_text_format: None,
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
                label: prim.to_string(),
                kind: Some(CompletionItemKind::Struct as u8),
                detail: Some("built-in type".to_string()),
                documentation: None,
                sort_text: Some(format!("2_{prim}")),
                filter_text: Some(prim.to_string()),
                insert_text: Some(prim.to_string()),
                insert_text_format: None,
            });
        }
    }

    // 4. Avoid suggesting a test-only import as a production dependency.
    for &(std_mod, _) in STDLIB_MODULES {
        if !in_test
            && scope.is_some_and(|scope| {
                scope.test_import_spans.contains_key(std_mod)
                    && !scope.imported_names.contains_key(std_mod)
            })
        {
            continue;
        }
        if matches(std_mod) && seen.insert(format!("mod:{std_mod}")) {
            items.push(CompletionItem {
                label: std_mod.to_string(),
                kind: Some(CompletionItemKind::Module as u8),
                detail: Some("standard library module".to_string()),
                documentation: None,
                sort_text: Some(format!("3_{std_mod}")),
                filter_text: Some(std_mod.to_string()),
                insert_text: Some(std_mod.to_string()),
                insert_text_format: None,
            });
        }
    }
    if let Some(scope) = snap.ctx.modules.get(&mod_id) {
        for imp_name in scope
            .imported_names
            .keys()
            .chain(scope.test_imported_names.keys().filter(|_| in_test))
        {
            if matches(imp_name) && seen.insert(format!("mod:{imp_name}")) {
                items.push(CompletionItem {
                    label: imp_name.clone(),
                    kind: Some(CompletionItemKind::Module as u8),
                    detail: Some("imported module".to_string()),
                    documentation: None,
                    sort_text: Some(format!("3_{imp_name}")),
                    filter_text: Some(imp_name.clone()),
                    insert_text: Some(imp_name.clone()),
                    insert_text_format: None,
                });
            }
        }
    }

    // 5. Reserved and contextual keywords.
    for kw in FINCH_KEYWORDS {
        if matches(kw) && seen.insert(format!("kw:{kw}")) {
            items.push(CompletionItem {
                label: kw.to_string(),
                kind: Some(CompletionItemKind::Keyword as u8),
                detail: Some("keyword".to_string()),
                documentation: None,
                sort_text: Some(format!("4_{kw}")),
                filter_text: Some(kw.to_string()),
                insert_text: Some(kw.to_string()),
                insert_text_format: None,
            });
        }
    }

    sort_completion_items(&mut items);
    items
}

fn format_completion_callable_label(sig: &FuncSig) -> String {
    if sig.params.is_empty() {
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

/// Given `... mod_name.TypeName.` where `dot_offset` points at the trailing `.`,
/// returns `Some("mod_name")`.
fn preceding_dot_ident_before_recv(text: &str, dot_offset: usize, recv_len: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let mut end = dot_offset.min(bytes.len());
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    let ident_start = end.checked_sub(recv_len)?;
    let mut scan = ident_start;
    while scan > 0 && matches!(bytes[scan - 1], b' ' | b'\t') {
        scan -= 1;
    }
    if scan == 0 || bytes[scan - 1] != b'.' {
        return None;
    }
    let mut qual_end = scan - 1;
    while qual_end > 0 && matches!(bytes[qual_end - 1], b' ' | b'\t') {
        qual_end -= 1;
    }
    let mut qual_start = qual_end;
    while qual_start > 0 && is_ident_continue(bytes[qual_start - 1]) {
        qual_start -= 1;
    }
    if qual_start == qual_end {
        return None;
    }
    text.get(qual_start..qual_end)
}
