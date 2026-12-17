//! Rich Markdown `textDocument/hover` provider for Finch declarations, locals,
//! calls, synthesized `init`/`copy`, fields, enum variants, `TypeFacts`, and prelude/stdlib items.

use finch_diagnostics::{BytePos, FileId, Span};
use finch_sema::{CallTarget, DefId, HirExprKind, ModuleId, WellKnown};

use crate::analysis::goto::{SymbolTarget, resolve_symbol_at};
use crate::analysis::{
    builtin_properties_for_ty, find_enclosing_function, find_innermost_expr, find_local,
    format_func_sig, format_markdown_hover, format_struct_copy_sig, format_struct_init_sig,
    format_type_facts, well_known_doc,
};
use crate::position::{span_to_range, utf16_to_byte_pos};
use crate::protocol::{Hover, MarkupContent, Position};
use crate::workspace::AnalysisSnapshot;

/// Computes `textDocument/hover` for `(uri, pos)`.
pub fn hover_at(snap: &AnalysisSnapshot, uri: &str, pos: Position) -> Option<Hover> {
    let file_id = snap.file_id_for_uri(uri)?;
    let file = snap.sema.source_map.get(file_id)?;
    let offset = utf16_to_byte_pos(file, pos);
    let mod_id = snap
        .module_for_file(file_id)
        .unwrap_or(snap.ctx.root_module);

    // 1. Check expression-specific hovers (e.g., synthesized `copy(...)`, `init(...)`, built-in properties)
    // before falling back to generic `SymbolTarget` rendering so `copy(...)` shows its full signature.
    if let Some(hover) = hover_special_expr(snap, file_id, mod_id, offset) {
        return Some(hover);
    }

    // 2. Resolve semantic target under cursor and render rich Markdown.
    let (target, hit_span) = resolve_symbol_at(snap, file_id, offset)?;
    let markdown = render_target_hover(snap, mod_id, &target)?;
    let range = if hit_span.file == file_id && !hit_span.is_dummy() {
        Some(span_to_range(file, hit_span))
    } else {
        None
    };

    Some(Hover {
        contents: MarkupContent::markdown(markdown),
        range,
    })
}

fn hover_special_expr(
    snap: &AnalysisSnapshot,
    file_id: FileId,
    mod_id: ModuleId,
    offset: BytePos,
) -> Option<Hover> {
    let file = snap.sema.source_map.get(file_id)?;
    let func = find_enclosing_function(snap, file_id, offset)?;
    let (expr, locals) = find_innermost_expr(func, file_id, offset)?;

    match &expr.kind {
        HirExprKind::Call {
            target: CallTarget::StructCopy { struct_def, .. },
            ..
        } => {
            let st = snap.ctx.structs.get(struct_def)?;
            let sig = format_struct_copy_sig(&snap.ctx, st, mod_id);
            let md = format_markdown_hover(
                &sig,
                Some("Compiler-synthesized copy operation. Omitted fields retain their values."),
                None,
            );
            return Some(Hover {
                contents: MarkupContent::markdown(md),
                range: Some(span_to_range(file, expr.span)),
            });
        }
        HirExprKind::Call {
            target: CallTarget::StructInit { struct_def, .. },
            ..
        } => {
            // If cursor is on an argument label, let `resolve_symbol_at` handle field hover!
            if let Some((_, id_span)) = crate::analysis::ident_at_offset(file, offset)
                && file
                    .source()
                    .get(id_span.end.to_usize()..)
                    .is_some_and(|rest| rest.trim_start().starts_with(':'))
            {
                return None;
            }
            let st = snap.ctx.structs.get(struct_def)?;
            let sig = format_struct_init_sig(&snap.ctx, st, mod_id);
            let doc = snap.doc_for_span(st.span);
            let facts = snap
                .ctx
                .type_facts
                .get(struct_def)
                .and_then(format_type_facts);
            let md = format_markdown_hover(&sig, doc, facts.as_deref());
            return Some(Hover {
                contents: MarkupContent::markdown(md),
                range: Some(span_to_range(file, expr.span)),
            });
        }
        HirExprKind::FieldAccess {
            receiver,
            field_name,
            ..
        }
        | HirExprKind::OptionalChainField {
            receiver,
            field_name,
            ..
        } => {
            // Built-in properties on String, Array, Dict, Set, Optional, Result, Views.
            for (prop_name, prop_ty, prop_doc) in builtin_properties_for_ty(&snap.ctx, &receiver.ty)
            {
                if prop_name == *field_name {
                    let sig = format!("var {prop_name}: {prop_ty}");
                    let md = format_markdown_hover(&sig, Some(prop_doc), None);
                    return Some(Hover {
                        contents: MarkupContent::markdown(md),
                        range: Some(span_to_range(file, expr.span)),
                    });
                }
            }
        }
        HirExprKind::Local(local_id) => {
            let local = find_local(&locals, *local_id)?;
            let kw = if local.is_param {
                "param"
            } else if local.is_par_let {
                "par let"
            } else if local.is_var {
                "var"
            } else {
                "let"
            };
            let sending = if local.is_sending { "sending " } else { "" };
            let sig = format!(
                "{kw} {}: {sending}{}",
                local.name,
                snap.ctx.display_ty(&local.ty)
            );
            let md = format_markdown_hover(&sig, None, None);
            return Some(Hover {
                contents: MarkupContent::markdown(md),
                range: Some(span_to_range(file, expr.span)),
            });
        }
        _ => {}
    }
    None
}

fn render_target_hover(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    target: &SymbolTarget,
) -> Option<String> {
    match target {
        SymbolTarget::Local { func_def, local_id } => {
            let mut found = None;
            for hir_mod in snap.sema.package.modules.values() {
                for f in crate::analysis::iter_module_functions(hir_mod) {
                    if f.def_id == *func_def
                        && let Some(l) = f.locals.iter().find(|l| l.id == *local_id)
                    {
                        found = Some(l);
                        break;
                    }
                }
            }
            let local = found?;
            let kw = if local.is_param {
                "param"
            } else if local.is_par_let {
                "par let"
            } else if local.is_var {
                "var"
            } else {
                "let"
            };
            let sending = if local.is_sending { "sending " } else { "" };
            let sig = format!(
                "{kw} {}: {sending}{}",
                local.name,
                snap.ctx.display_ty(&local.ty)
            );
            Some(format_markdown_hover(&sig, None, None))
        }
        SymbolTarget::Def(def_id) => render_def_hover(snap, mod_id, *def_id),
        SymbolTarget::Field {
            owner_def,
            field_index,
            ..
        } => render_field_hover(snap, *owner_def, *field_index),
        SymbolTarget::EnumCase { enum_def, tag, .. } => {
            render_enum_case_hover(snap, *enum_def, *tag)
        }
        SymbolTarget::Module(target_mod) => {
            let scope = snap.ctx.modules.get(target_mod)?;
            let sig = format!("module {}", scope.name);
            let extra = snap
                .external_module_locations
                .contains_key(target_mod)
                .then_some("Rust FFI binding module (`[rust.*]` in `finch.toml`)");
            Some(format_markdown_hover(&sig, None, extra))
        }
    }
}

fn render_def_hover(snap: &AnalysisSnapshot, mod_id: ModuleId, def_id: DefId) -> Option<String> {
    let wk_doc = WellKnown::from_def_id(def_id).and_then(well_known_doc);

    if let Some(func_sig) = snap.ctx.funcs.get(&def_id) {
        let sig = format_func_sig(&snap.ctx, func_sig);
        let doc = snap
            .doc_for_span(func_sig.span)
            .or_else(|| snap.external_def_docs.get(&def_id).map(String::as_str))
            .or(wk_doc);
        let mut extra_parts = Vec::new();
        if let Some(owner) = &func_sig.owner_ty {
            extra_parts.push(format!("Member of `{}`", snap.ctx.display_ty(owner)));
        }
        if let Some(exit_sum) = snap.ctx.exit_summaries.get(&def_id)
            && exit_sum.is_exit_safe()
        {
            extra_parts.push("`onExit`-safe".to_string());
        }
        let extra = if extra_parts.is_empty() {
            None
        } else {
            Some(extra_parts.join(" · "))
        };
        return Some(format_markdown_hover(&sig, doc, extra.as_deref()));
    }

    if let Some(st) = snap.ctx.structs.get(&def_id) {
        let vis = if st.vis.is_pub() { "pub " } else { "" };
        let generics = format_generics(&snap.ctx, &st.generics);
        let mut sig = format!("{vis}struct {}{generics}", st.name);
        if !st.fields.is_empty() {
            sig.push_str(" {\n");
            for f in &st.fields {
                if !crate::analysis::is_visible_from(f.vis, st.module_id, mod_id) {
                    continue;
                }
                let fv = if f.vis.is_pub() { "pub " } else { "" };
                let kw = if f.is_var { "var" } else { "let" };
                sig.push_str(&format!(
                    "    {fv}{kw} {}: {}\n",
                    f.name,
                    snap.ctx.display_ty(&f.ty)
                ));
            }
            sig.push('}');
        }
        let doc = snap.doc_for_span(st.span).or(wk_doc);
        let facts = snap.ctx.type_facts.get(&def_id).and_then(format_type_facts);
        return Some(format_markdown_hover(&sig, doc, facts.as_deref()));
    }

    if let Some(cl) = snap.ctx.classes.get(&def_id) {
        let vis = if cl.vis.is_pub() { "pub " } else { "" };
        let generics = format_generics(&snap.ctx, &cl.generics);
        let mut sig = format!("{vis}class {}{generics}", cl.name);
        if !cl.fields.is_empty() {
            sig.push_str(" {\n");
            for f in &cl.fields {
                if !crate::analysis::is_visible_from(f.vis, cl.module_id, mod_id) {
                    continue;
                }
                let fv = if f.vis.is_pub() { "pub " } else { "" };
                let wk = if f.is_weak { "weak " } else { "" };
                let kw = if f.is_var { "var" } else { "let" };
                sig.push_str(&format!(
                    "    {fv}{wk}{kw} {}: {}\n",
                    f.name,
                    snap.ctx.display_ty(&f.ty)
                ));
            }
            sig.push('}');
        }
        let doc = snap.doc_for_span(cl.span).or(wk_doc);
        let facts = snap.ctx.type_facts.get(&def_id).and_then(format_type_facts);
        return Some(format_markdown_hover(&sig, doc, facts.as_deref()));
    }

    if let Some(en) = snap.ctx.enums.get(&def_id) {
        let vis = if en.vis.is_pub() { "pub " } else { "" };
        let generics = format_generics(&snap.ctx, &en.generics);
        let mut sig = format!("{vis}enum {}{generics}", en.name);
        if !en.cases.is_empty() {
            sig.push_str(" {\n");
            for c in &en.cases {
                if c.payload.is_empty() {
                    sig.push_str(&format!("    case {}\n", c.name));
                } else {
                    let ps: Vec<String> =
                        c.payload.iter().map(|t| snap.ctx.display_ty(t)).collect();
                    sig.push_str(&format!("    case {}({})\n", c.name, ps.join(", ")));
                }
            }
            sig.push('}');
        }
        let doc = snap.doc_for_span(en.span).or(wk_doc);
        let facts = snap.ctx.type_facts.get(&def_id).and_then(format_type_facts);
        return Some(format_markdown_hover(&sig, doc, facts.as_deref()));
    }

    if let Some(tr) = snap.ctx.traits.get(&def_id) {
        let vis = if tr.vis.is_pub() { "pub " } else { "" };
        let generics = format_generics(&snap.ctx, &tr.generics);
        let sig = format!("{vis}trait {}{generics}", tr.name);
        let doc = snap.doc_for_span(tr.span).or(wk_doc);
        return Some(format_markdown_hover(&sig, doc, None));
    }

    if let Some(ta) = snap.ctx.type_aliases.get(&def_id) {
        let vis = if ta.vis.is_pub() { "pub " } else { "" };
        let generics = format_generics(&snap.ctx, &ta.generics);
        let sig = format!(
            "{vis}typealias {}{generics} = {}",
            ta.name,
            snap.ctx.display_ty(&ta.target)
        );
        let doc = snap.doc_for_span(ta.span).or(wk_doc);
        return Some(format_markdown_hover(&sig, doc, None));
    }

    if let Some(op) = snap.ctx.opaques.get(&def_id) {
        let generics = format_generics(&snap.ctx, &op.generics);
        let sig = format!("type {}{generics}", op.name);
        let doc = snap
            .doc_for_span(op.span)
            .or_else(|| snap.external_def_docs.get(&def_id).map(String::as_str))
            .or(wk_doc);
        let facts = snap
            .ctx
            .type_facts
            .get(&def_id)
            .or(Some(&op.facts))
            .and_then(format_type_facts);
        return Some(format_markdown_hover(&sig, doc, facts.as_deref()));
    }

    if let Some(ml) = snap.ctx.module_lets.get(&def_id) {
        let vis = if ml.vis.is_pub() { "pub " } else { "" };
        let sig = format!("{vis}let {}: {}", ml.name, snap.ctx.display_ty(&ml.ty));
        let doc = snap.doc_for_span(ml.span);
        return Some(format_markdown_hover(&sig, doc, None));
    }

    // Computed properties stored on structs/classes.
    for st in snap.ctx.structs.values() {
        if let Some(prop) = st.computed_props.iter().find(|p| p.def_id == def_id) {
            let vis = if prop.vis.is_pub() { "pub " } else { "" };
            let sig = format!("{vis}var {}: {}", prop.name, snap.ctx.display_ty(&prop.ty));
            let doc = snap.doc_for_span(prop.span);
            return Some(format_markdown_hover(
                &sig,
                doc,
                Some(&format!("Computed property on `{}`", st.name)),
            ));
        }
    }
    for cl in snap.ctx.classes.values() {
        if let Some(prop) = cl.computed_props.iter().find(|p| p.def_id == def_id) {
            let vis = if prop.vis.is_pub() { "pub " } else { "" };
            let sig = format!("{vis}var {}: {}", prop.name, snap.ctx.display_ty(&prop.ty));
            let doc = snap.doc_for_span(prop.span);
            return Some(format_markdown_hover(
                &sig,
                doc,
                Some(&format!("Computed property on `{}`", cl.name)),
            ));
        }
    }

    let info = snap.ctx.defs.get(&def_id)?;
    let sig = info.name.clone();
    Some(format_markdown_hover(&sig, wk_doc, None))
}

fn render_field_hover(
    snap: &AnalysisSnapshot,
    owner_def: DefId,
    field_index: usize,
) -> Option<String> {
    let (owner_name, field) = if let Some(st) = snap.ctx.structs.get(&owner_def) {
        (st.name.as_str(), st.fields.get(field_index)?)
    } else if let Some(cl) = snap.ctx.classes.get(&owner_def) {
        (cl.name.as_str(), cl.fields.get(field_index)?)
    } else {
        return None;
    };

    let vis = if field.vis.is_pub() { "pub " } else { "" };
    let weak = if field.is_weak { "weak " } else { "" };
    let kw = if field.is_var { "var" } else { "let" };
    let def_suffix = if field.default_expr.is_some() || field.default_const.is_some() {
        " = ..."
    } else {
        ""
    };
    let sig = format!(
        "{vis}{weak}{kw} {}: {}{def_suffix}",
        field.name,
        snap.ctx.display_ty(&field.ty)
    );
    let doc = snap.doc_for_span(field.span);
    Some(format_markdown_hover(
        &sig,
        doc,
        Some(&format!("Field of `{owner_name}`")),
    ))
}

fn render_enum_case_hover(snap: &AnalysisSnapshot, enum_def: DefId, tag: u32) -> Option<String> {
    let en = snap.ctx.enums.get(&enum_def)?;
    let case = en.cases.iter().find(|c| c.tag == tag)?;
    let sig = if case.payload.is_empty() {
        format!("case {}.{}", en.name, case.name)
    } else {
        let ps: Vec<String> = case
            .payload
            .iter()
            .map(|t| snap.ctx.display_ty(t))
            .collect();
        format!("case {}.{}({})", en.name, case.name, ps.join(", "))
    };
    let doc = snap.doc_for_span(case.span);
    Some(format_markdown_hover(&sig, doc, None))
}

fn format_generics(
    ctx: &finch_sema::collect::SemaContext,
    generics: &[finch_sema::hir::HirGenericParam],
) -> String {
    if generics.is_empty() {
        return String::new();
    }
    let parts: Vec<String> = generics
        .iter()
        .map(|g| {
            if g.bounds.is_empty() {
                g.name.clone()
            } else {
                let bs: Vec<String> = g.bounds.iter().map(|b| ctx.def_name(*b)).collect();
                format!("{}: {}", g.name, bs.join(" & "))
            }
        })
        .collect();
    format!("<{}>", parts.join(", "))
}

/// Public helper for formatting hover Markdown for a given span (re-exported for tests if needed).
pub fn doc_for_span(snap: &AnalysisSnapshot, span: Span) -> Option<&str> {
    snap.doc_for_span(span)
}
