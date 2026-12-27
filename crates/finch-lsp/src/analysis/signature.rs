//! `textDocument/signatureHelp` (`(` and `,` triggers) showing ordered argument
//! labels, parameter types, return type, and active parameter index.

use finch_diagnostics::BytePos;
use finch_sema::collect::{FieldInfo, FuncSig, SemaContext};
use finch_sema::{ModuleId, Ty};
use finch_syntax::lexer::token::TokenKind;

use crate::analysis::cursor_tokens::CursorTokens;
use crate::analysis::member_lookup::{
    DotReceiver, ReceiverPatchMode, ReceiverQuery, dot_receiver_candidates, enum_cases_for_type,
    instance_methods_on_ty, leading_dot_enums, resolve_receiver_ty, static_inherent_methods,
    static_primitive_methods, unwrap_optional_chain_ty, visible_synthesized_copy,
};
use crate::analysis::{
    MemberwiseOp, MemberwiseParams, checked_function, format_func_sig, format_param_sig,
    in_test_body, is_visible_from, memberwise_params, move_requirement, native_doc_for_def,
    native_doc_for_enum_case, resolve_visible_type, struct_memberwise_params,
};
use crate::position::utf16_pos_to_byte_offset_str;
use crate::protocol::{
    MarkupContent, ParameterInformation, Position, SignatureHelp, SignatureInformation,
};
use crate::workspace::{AnalysisSnapshot, Workspace};

/// Located enclosing call site around the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveCallSite {
    /// Index of the token of the opening `(`.
    lparen: usize,
    /// Zero-based index of the argument at cursor (number of top-level commas seen).
    active_param: u32,
}

/// Computes `textDocument/signatureHelp` for `(uri, pos)`.
pub fn signature_help_at(
    workspace: &mut Workspace,
    uri: &str,
    pos: Position,
) -> Option<SignatureHelp> {
    let text = workspace.document_text(uri)?;
    let snap = workspace.snapshot_for_uri(uri)?;
    let last_good = workspace.last_good_for_uri(uri);

    let cursor_byte = utf16_pos_to_byte_offset_str(&text, pos).min(text.len());
    let tokens = CursorTokens::before(&text, cursor_byte)?;
    let call_site = find_active_call_site(&tokens)?;

    let file_id = snap.file_id_for_uri(uri);
    let mod_id = file_id
        .and_then(|fid| snap.module_for_file(fid))
        .unwrap_or(snap.ctx.root_module);

    let in_test =
        file_id.is_some_and(|id| in_test_body(&snap, id, BytePos::new(cursor_byte as u32)));
    let callee = tokens.callee_before(call_site.lparen)?;
    let callee_name = tokens.word(callee)?;
    let dot_before_callee = tokens
        .dot_before(callee)
        .and_then(|dot| tokens.dot_site(dot));

    let mut signatures = Vec::new();

    if let Some(site) = dot_before_callee {
        let dot_offset = site.offset;
        if !site.has_receiver {
            // A leading-dot enum constructor (`.ok(`, `.some(`, ...).
            for (en, _) in leading_dot_enums(&snap, mod_id, in_test) {
                if let Some(case) = en.cases.iter().find(|c| c.name == callee_name) {
                    signatures.push(enum_case_signature(&snap.ctx, &snap, &en.name, case));
                }
            }
        } else {
            // 1. A call on a type or a module: `stats.Accumulator.new(`, `io.open(`, `Set.of(`.
            for candidate in
                dot_receiver_candidates(&snap, file_id, mod_id, in_test, &site.path, dot_offset)
            {
                match candidate {
                    DotReceiver::Type(def) => {
                        collect_static_or_enum_sigs(
                            &snap,
                            mod_id,
                            def,
                            callee_name,
                            &mut signatures,
                        );
                    }
                    DotReceiver::Module(module) => {
                        collect_module_func_sigs(
                            &snap,
                            module,
                            mod_id,
                            callee_name,
                            &mut signatures,
                        );
                    }
                    DotReceiver::Primitive(name) => {
                        for sig in static_primitive_methods(&snap, name) {
                            if sig.name == callee_name {
                                signatures.push(func_sig_to_signature_info(&snap, sig));
                            }
                        }
                    }
                }
                if !signatures.is_empty() {
                    break;
                }
            }
            // 2. Receiver method / synthesized `copy(...)` call.
            if signatures.is_empty() {
                let query = ReceiverQuery {
                    workspace,
                    snap: &snap,
                    last_good: last_good.as_deref(),
                    uri,
                    text: &text,
                    file_id,
                    mod_id,
                };
                if let Some(raw_ty) = resolve_receiver_ty(
                    &query,
                    dot_offset,
                    site.path.last().copied(),
                    ReceiverPatchMode::ToLineEnd,
                ) {
                    let recv_ty = unwrap_optional_chain_ty(raw_ty, site.is_optional_chain);
                    collect_method_sigs_on_ty(
                        &snap,
                        mod_id,
                        in_test,
                        &recv_ty,
                        callee_name,
                        &mut signatures,
                    );
                    if signatures.is_empty() {
                        for sig in super::bound_methods(
                            &snap,
                            &recv_ty,
                            file_id,
                            BytePos::new(dot_offset as u32),
                        ) {
                            if sig.name == callee_name {
                                signatures.push(func_sig_to_signature_info(&snap, sig));
                            }
                        }
                    }
                }
            }
        }
    } else {
        // Unqualified call: free function in module/prelude, or struct/class `init`.
        collect_module_func_sigs(&snap, mod_id, mod_id, callee_name, &mut signatures);
        collect_module_func_sigs(
            &snap,
            ModuleId::PRELUDE,
            mod_id,
            callee_name,
            &mut signatures,
        );
        if let Some(type_def) = resolve_visible_type(&snap.ctx, mod_id, callee_name, in_test) {
            collect_type_init_sigs(&snap, mod_id, type_def, &mut signatures);
        }
    }

    if signatures.is_empty() {
        return None;
    }

    // Pick the signature with enough parameters (if overloaded by labels/arity), defaulting to 0.
    let active_sig_idx = signatures
        .iter()
        .position(|s| {
            s.parameters
                .as_ref()
                .is_some_and(|ps| (call_site.active_param as usize) < ps.len())
        })
        .unwrap_or(0);

    Some(SignatureHelp {
        signatures,
        active_signature: Some(active_sig_idx as u32),
        active_parameter: Some(call_site.active_param),
    })
}

/// Scans backward from the cursor through the tokens to find the enclosing
/// unmatched `(` and counts top-level commas at that paren nesting level.
/// Tokens ensure that regular strings, raw strings (`#"..."#`), f-strings, and
/// line/block comments never confuse active call-site detection.
fn find_active_call_site(tokens: &CursorTokens<'_>) -> Option<ActiveCallSite> {
    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut comma_count: u32 = 0;

    for (index, tok) in tokens.tokens().iter().enumerate().rev() {
        match tok.kind {
            TokenKind::RParen => paren_depth += 1,
            TokenKind::LParen => {
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                    return Some(ActiveCallSite {
                        lparen: index,
                        active_param: comma_count,
                    });
                }
                paren_depth = (paren_depth - 1).max(0);
            }
            TokenKind::RBracket => bracket_depth += 1,
            TokenKind::LBracket => bracket_depth = (bracket_depth - 1).max(0),
            TokenKind::RBrace | TokenKind::FieldEnd | TokenKind::DimensionEnd => brace_depth += 1,
            TokenKind::LBrace | TokenKind::FieldStart | TokenKind::DimensionStart => {
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                    // Entered enclosing block or interpolation field before finding any call `(`.
                    return None;
                }
                brace_depth = (brace_depth - 1).max(0);
            }
            TokenKind::Comma if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                comma_count = comma_count.saturating_add(1);
            }
            TokenKind::Semi if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                return None;
            }
            _ => {}
        }
    }
    None
}

fn func_sig_to_signature_info(snap: &AnalysisSnapshot, sig: &FuncSig) -> SignatureInformation {
    let label = format_func_sig(&snap.ctx, sig);
    let checked = checked_function(snap, sig.def_id);
    let implicit = checked.map_or(0, |f| f.params.len().saturating_sub(sig.params.len()));
    let parameters: Vec<ParameterInformation> = sig
        .params
        .iter()
        .enumerate()
        .map(|(idx, p)| ParameterInformation {
            label: format_param_sig(&snap.ctx, p),
            documentation: checked
                .and_then(|f| f.params.get(idx + implicit))
                .and_then(|param| move_requirement(snap, param))
                .map(MarkupContent::markdown),
        })
        .collect();
    let doc = snap
        .doc_for_span(sig.span)
        .or_else(|| native_doc_for_def(&snap.ctx, sig.def_id))
        .map(MarkupContent::markdown);
    SignatureInformation {
        label,
        documentation: doc,
        parameters: Some(parameters),
        active_parameter: None,
    }
}

fn collect_module_func_sigs(
    snap: &AnalysisSnapshot,
    target_mod: ModuleId,
    caller_mod: ModuleId,
    name: &str,
    out: &mut Vec<SignatureInformation>,
) {
    let Some(scope) = snap.ctx.modules.get(&target_mod) else {
        return;
    };
    let Some(ids) = scope.funcs_by_base.get(name) else {
        return;
    };
    let same_mod = target_mod == caller_mod || target_mod == ModuleId::PRELUDE;
    for &def_id in ids {
        if let Some(sig) = snap.ctx.funcs.get(&def_id)
            && (same_mod || sig.vis.is_pub())
        {
            out.push(func_sig_to_signature_info(snap, sig));
        }
    }
}

fn collect_type_init_sigs(
    snap: &AnalysisSnapshot,
    caller_mod: ModuleId,
    type_def: finch_sema::DefId,
    out: &mut Vec<SignatureInformation>,
) {
    // Explicit initializers first.
    if let Some(inits) = snap.ctx.explicit_inits.get(&type_def) {
        for &init_id in inits {
            if let Some(sig) = snap.ctx.funcs.get(&init_id)
                && is_visible_from(sig.vis, sig.module_id, caller_mod)
            {
                out.push(func_sig_to_signature_info(snap, sig));
            }
        }
    }
    // Synthesized memberwise struct init.
    if let Some(st) = snap.ctx.structs.get(&type_def)
        && let Some(ops) = &st.synthesized_ops
        && is_visible_from(ops.vis, st.module_id, caller_mod)
    {
        let init = struct_memberwise_params(&snap.ctx, st, caller_mod, MemberwiseOp::Init);
        let doc = snap.doc_for_span(st.span).map(MarkupContent::markdown);
        out.push(memberwise_signature(snap, init, doc));
    }
    // Synthesized class init (module-private).
    if let Some(cl) = snap.ctx.classes.get(&type_def)
        && cl.synthesized_init.is_some()
        && cl.module_id == caller_mod
    {
        let ty = (cl.name.as_str(), cl.module_id, cl.fields.as_slice());
        let init = memberwise_params(&snap.ctx, "init", ty, caller_mod, MemberwiseOp::Init);
        let doc = snap.doc_for_span(cl.span).map(MarkupContent::markdown);
        out.push(memberwise_signature(snap, init, doc));
    }
}

/// Shows a memberwise operation with the documentation of each field.
fn memberwise_signature(
    snap: &AnalysisSnapshot,
    op: MemberwiseParams<'_>,
    documentation: Option<MarkupContent>,
) -> SignatureInformation {
    let parameter = |(label, field): (String, &FieldInfo)| ParameterInformation {
        label,
        documentation: snap.doc_for_span(field.span).map(MarkupContent::markdown),
    };
    SignatureInformation {
        label: op.label,
        documentation,
        parameters: Some(op.params.into_iter().map(parameter).collect()),
        active_parameter: None,
    }
}

fn collect_static_or_enum_sigs(
    snap: &AnalysisSnapshot,
    caller_mod: ModuleId,
    type_def: finch_sema::DefId,
    member_name: &str,
    out: &mut Vec<SignatureInformation>,
) {
    if let Some((enum_name, cases)) = enum_cases_for_type(snap, type_def)
        && let Some(case) = cases.iter().find(|c| c.name == member_name)
    {
        out.push(enum_case_signature(&snap.ctx, snap, enum_name, case));
    }
    for sig in static_inherent_methods(snap, caller_mod, type_def) {
        if sig.name == member_name {
            out.push(func_sig_to_signature_info(snap, sig));
        }
    }
}

fn collect_method_sigs_on_ty(
    snap: &AnalysisSnapshot,
    caller_mod: ModuleId,
    in_test: bool,
    recv_ty: &Ty,
    method_name: &str,
    out: &mut Vec<SignatureInformation>,
) {
    // Synthesized `copy(...)` on structs.
    if method_name == "copy"
        && let Some(st) = visible_synthesized_copy(&snap.ctx, recv_ty, caller_mod)
    {
        let copy = struct_memberwise_params(&snap.ctx, st, caller_mod, MemberwiseOp::Copy);
        let doc = MarkupContent::markdown("Synthesized struct copy operation.");
        out.push(memberwise_signature(snap, copy, Some(doc)));
    }

    for (_source, sig) in instance_methods_on_ty(snap, caller_mod, in_test, recv_ty, false) {
        if sig.name == method_name {
            out.push(func_sig_to_signature_info(snap, sig));
        }
    }
}

fn enum_case_signature(
    ctx: &SemaContext,
    snap: &AnalysisSnapshot,
    enum_name: &str,
    case: &finch_sema::collect::EnumCaseInfo,
) -> SignatureInformation {
    let params: Vec<ParameterInformation> = super::case_parameters(ctx, case)
        .into_iter()
        .map(|label| ParameterInformation {
            label,
            documentation: None,
        })
        .collect();
    let param_str: Vec<&str> = params.iter().map(|p| p.label.as_str()).collect();
    let label = format!("case {enum_name}.{}({})", case.name, param_str.join(", "));
    SignatureInformation {
        label,
        documentation: snap
            .doc_for_span(case.span)
            .or_else(|| native_doc_for_enum_case(enum_name, &case.name))
            .map(MarkupContent::markdown),
        parameters: Some(params),
        active_parameter: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active(src: &str) -> Option<(usize, u32)> {
        let tokens = CursorTokens::before(src, src.len())?;
        let site = find_active_call_site(&tokens)?;
        let lparen = tokens.tokens()[site.lparen].span.start.to_usize();
        Some((lparen, site.active_param))
    }

    #[test]
    fn raw_strings_do_not_confuse_call_site_or_param_index() {
        assert_eq!(active(r##"foo(#"a(b, c"#"##), Some((3, 0)));
        assert_eq!(active(r##"foo(#"https://example.com"#, "##), Some((3, 1)));
        assert_eq!(active(r###"foo(##"a#"b(c, d"##, "###), Some((3, 1)));
        assert_eq!(active(r##"foo(#"a(b, c"##), Some((3, 0)));
        assert_eq!(active(r##"foo(a, #"x)"#, b"##), Some((3, 2)));
    }

    #[test]
    fn comments_do_not_confuse_call_site_or_param_index() {
        assert_eq!(active("foo(a, /* ( , ) */ b, "), Some((3, 2)));
        assert_eq!(active("foo(a, // ( , )\n b"), Some((3, 1)));
        assert_eq!(active("foo(a, // \"\n b, "), Some((3, 2)));
        assert_eq!(active("foo(a, /* outer /* ( , */ ) */ b"), Some((3, 1)));
    }

    #[test]
    fn strings_and_f_strings_preserve_active_call_site() {
        assert_eq!(active(r#"foo("a(b, c", "#), Some((3, 1)));
        assert_eq!(active(r#"foo("/* )", "#), Some((3, 1)));
        assert_eq!(active(r#"foo(f"{bar(1, 2)}", "#), Some((3, 1)));
        assert_eq!(active(r#"foo(f"{bar(1, "#), Some((10, 1)));
        assert_eq!(active(r#"foo(f"{x"#), None);
    }

    #[test]
    fn incomplete_and_closed_calls() {
        assert_eq!(active("foo("), Some((3, 0)));
        assert_eq!(active("foo(a, b)"), None);
        assert_eq!(active("foo(bar(1, 2), "), Some((3, 1)));
        assert_eq!(active("foo(a, { b, "), None);
        assert_eq!(active("foo(a, { x, y }, "), Some((3, 2)));
        assert_eq!(active("foo(a; b"), None);
    }
}
