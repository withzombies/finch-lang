//! `textDocument/signatureHelp` (`(` and `,` triggers) showing ordered argument
//! labels, parameter types, return type, and active parameter index.

use finch_diagnostics::{BytePos, FileId};
use finch_sema::collect::{FuncSig, SemaContext};
use finch_sema::{ModuleId, Ty, WellKnown};

use crate::analysis::{
    builtin_method_key, checked_function, find_enclosing_function, find_innermost_expr,
    format_func_sig, format_param_sig, format_struct_copy_sig, format_struct_init_sig,
    in_test_body, is_ident_continue, is_visible_from, move_requirement, resolve_module_qualifier,
    resolve_visible_type, well_known_doc,
};
use crate::position::utf16_pos_to_byte_offset_str;
use crate::protocol::{
    MarkupContent, ParameterInformation, Position, SignatureHelp, SignatureInformation,
};
use crate::workspace::{AnalysisSnapshot, Workspace};

/// Located enclosing call site around the cursor.
#[derive(Debug, Clone)]
struct ActiveCallSite {
    /// Byte offset of the opening `(`.
    lparen_offset: usize,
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
    let call_site = find_active_call_site(&text, cursor_byte)?;

    let file_id = snap.file_id_for_uri(uri);
    let mod_id = file_id
        .and_then(|fid| snap.module_for_file(fid))
        .unwrap_or(snap.ctx.root_module);

    let in_test =
        file_id.is_some_and(|id| in_test_body(&snap, id, BytePos::new(cursor_byte as u32)));
    let (callee_name, dot_before_callee) =
        extract_callee_before_lparen(&text, call_site.lparen_offset)?;

    let mut signatures = Vec::new();

    if let Some(dot_offset) = dot_before_callee {
        // Check if leading-dot enum constructor (`.ok(`, `.some(`, ...).
        let before_dot = text
            .get(..dot_offset)
            .unwrap_or("")
            .trim_end_matches([' ', '\t']);
        let has_receiver = before_dot.as_bytes().last().is_some_and(|&b| {
            is_ident_continue(b) || matches!(b, b')' | b']' | b'"' | b'?' | b'!')
        });

        if !has_receiver {
            collect_leading_dot_case_sigs(&snap, mod_id, &callee_name, &mut signatures);
        } else {
            let recv_ident = trailing_ident_before(&text, dot_offset);
            // 1. Module-qualified call (`io.fn(`, `sync.withLocks(`, `math.add(`).
            if let Some(ident) = recv_ident.as_deref() {
                if let Some(target_mod) =
                    resolve_module_qualifier(&snap.ctx, mod_id, ident, in_test)
                {
                    collect_module_func_sigs(
                        &snap,
                        target_mod,
                        mod_id,
                        &callee_name,
                        &mut signatures,
                    );
                }
                if signatures.is_empty()
                    && let Some(type_def) = resolve_visible_type(&snap.ctx, mod_id, ident, in_test)
                {
                    collect_static_or_enum_sigs(
                        &snap,
                        mod_id,
                        type_def,
                        &callee_name,
                        &mut signatures,
                    );
                }
            }
            // 2. Receiver method / synthesized `copy(...)` call.
            if signatures.is_empty() {
                let recv_args = SigReceiverArgs {
                    workspace,
                    snap: &snap,
                    last_good: last_good.as_deref(),
                    uri,
                    text: &text,
                    file_id,
                    mod_id,
                };
                if let Some(recv_ty) =
                    resolve_receiver_ty_inner(&recv_args, dot_offset, recv_ident.as_deref())
                {
                    collect_method_sigs_on_ty(
                        &snap,
                        mod_id,
                        &recv_ty,
                        &callee_name,
                        &mut signatures,
                    );
                    if signatures.is_empty() {
                        for sig in super::range_methods(
                            &snap,
                            mod_id,
                            &recv_ty,
                            file_id,
                            BytePos::new(dot_offset as u32),
                            in_test,
                        ) {
                            if sig.name == callee_name {
                                signatures.push(func_sig_to_signature_info(&snap, &sig));
                            }
                        }
                        for sig in super::iteration_methods(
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
        collect_module_func_sigs(&snap, mod_id, mod_id, &callee_name, &mut signatures);
        collect_module_func_sigs(
            &snap,
            ModuleId::PRELUDE,
            mod_id,
            &callee_name,
            &mut signatures,
        );
        if let Some(type_def) = resolve_visible_type(&snap.ctx, mod_id, &callee_name, in_test) {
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

/// Scans backward from `cursor_byte` to find the enclosing unmatched `(` and counts
/// top-level commas at that paren nesting level, skipping strings and nested brackets.
fn find_active_call_site(text: &str, cursor_byte: usize) -> Option<ActiveCallSite> {
    let prefix = text.get(..cursor_byte)?;
    let bytes = prefix.as_bytes();

    // Forward-lex string regions so backward scan never gets fooled by `(` or `,` inside strings.
    let mut in_string = vec![false; bytes.len()];
    let mut i = 0usize;
    let mut inside_str = false;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if inside_str {
            in_string[i] = true;
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                inside_str = false;
            }
        } else if b == b'"' {
            inside_str = true;
            in_string[i] = true;
        }
        i += 1;
    }

    let mut paren_depth: i32 = 0;
    let mut bracket_depth: i32 = 0;
    let mut brace_depth: i32 = 0;
    let mut comma_count: u32 = 0;

    let mut pos = bytes.len();
    while pos > 0 {
        pos -= 1;
        if in_string[pos] {
            continue;
        }
        match bytes[pos] {
            b')' => paren_depth += 1,
            b'(' => {
                if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 {
                    return Some(ActiveCallSite {
                        lparen_offset: pos,
                        active_param: comma_count,
                    });
                }
                paren_depth = (paren_depth - 1).max(0);
            }
            b']' => bracket_depth += 1,
            b'[' => bracket_depth = (bracket_depth - 1).max(0),
            b'}' => brace_depth += 1,
            b'{' => {
                if brace_depth == 0 && paren_depth == 0 && bracket_depth == 0 {
                    // Entered enclosing block before finding any call `(`.
                    return None;
                }
                brace_depth = (brace_depth - 1).max(0);
            }
            b',' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                comma_count = comma_count.saturating_add(1);
            }
            b';' if paren_depth == 0 && bracket_depth == 0 && brace_depth == 0 => {
                return None;
            }
            _ => {}
        }
    }
    None
}

/// Extracts `(callee_ident, optional_dot_offset)` immediately preceding `lparen_offset`.
fn extract_callee_before_lparen(
    text: &str,
    lparen_offset: usize,
) -> Option<(String, Option<usize>)> {
    let before = text.get(..lparen_offset)?;
    let bytes = before.as_bytes();
    let mut end = bytes.len();
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    // Skip optional generic type argument list `foo<Int, String>(`.
    if end > 0 && bytes[end - 1] == b'>' {
        let mut depth = 0i32;
        while end > 0 {
            end -= 1;
            if bytes[end] == b'>' {
                depth += 1;
            } else if bytes[end] == b'<' {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
        }
    }
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    if end == 0 || !is_ident_continue(bytes[end - 1]) {
        return None;
    }
    let mut start = end;
    while start > 0 && is_ident_continue(bytes[start - 1]) {
        start -= 1;
    }
    let ident = before.get(start..end)?.to_string();

    let mut scan = start;
    while scan > 0 && matches!(bytes[scan - 1], b' ' | b'\t') {
        scan -= 1;
    }
    let dot_offset = if scan > 0 && bytes[scan - 1] == b'.' {
        let d = scan - 1;
        if d > 0 && bytes[d - 1] == b'?' {
            Some(d - 1)
        } else {
            Some(d)
        }
    } else {
        None
    };

    Some((ident, dot_offset))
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
    if ident.is_empty() {
        None
    } else {
        Some(ident.to_string())
    }
}

struct SigReceiverArgs<'a> {
    workspace: &'a Workspace,
    snap: &'a AnalysisSnapshot,
    last_good: Option<&'a AnalysisSnapshot>,
    uri: &'a str,
    text: &'a str,
    file_id: Option<FileId>,
    mod_id: ModuleId,
}

fn resolve_receiver_ty_inner(
    args: &SigReceiverArgs<'_>,
    dot_offset: usize,
    simple_ident: Option<&str>,
) -> Option<Ty> {
    let probe_pos = BytePos::new(dot_offset.saturating_sub(1) as u32);
    if let Some(fid) = args.file_id
        && let Some(func) = find_enclosing_function(args.snap, fid, probe_pos)
        && let Some((expr, _)) = find_innermost_expr(func, fid, probe_pos)
        && !expr.ty.is_error()
        && !expr.ty.contains_infer()
    {
        return Some(expr.ty.clone());
    }

    if let Some(ident) = simple_ident {
        if let Some(fid) = args.file_id
            && let Some(ty) = lookup_local_or_mod_ty(args.snap, fid, args.mod_id, probe_pos, ident)
        {
            return Some(ty);
        }
        if let Some(lg) = args.last_good
            && let Some(lg_fid) = lg.file_id_for_uri(args.uri)
        {
            let lg_mod = lg.module_for_file(lg_fid).unwrap_or(lg.ctx.root_module);
            if let Some(ty) = lookup_local_or_mod_ty(lg, lg_fid, lg_mod, probe_pos, ident) {
                return Some(ty);
            }
        }
    }

    // Fallback: patch from `dot_offset` to end-of-line with spaces and probe HIR.
    let line_end = args
        .text
        .get(dot_offset..)
        .and_then(|rest| rest.find('\n').map(|i| dot_offset + i))
        .unwrap_or(args.text.len());
    if args.text.is_char_boundary(dot_offset) && args.text.is_char_boundary(line_end) {
        let mut patched = String::with_capacity(args.text.len());
        if let (Some(head), Some(tail)) = (args.text.get(..dot_offset), args.text.get(line_end..)) {
            patched.push_str(head);
            for _ in dot_offset..line_end {
                patched.push(' ');
            }
            patched.push_str(tail);
            if let Some(psnap) = args.workspace.probe_with_patched_text(args.uri, patched)
                && let Some(pfid) = psnap.file_id_for_uri(args.uri)
                && let Some(func) = find_enclosing_function(&psnap, pfid, probe_pos)
                && let Some((expr, _)) = find_innermost_expr(func, pfid, probe_pos)
                && !expr.ty.is_error()
                && !expr.ty.contains_infer()
            {
                return Some(expr.ty.clone());
            }
        }
    }

    None
}

fn lookup_local_or_mod_ty(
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
        if let Some(local) = func.locals.iter().find(|l| l.name == ident)
            && !local.ty.is_error()
            && !local.ty.contains_infer()
        {
            return Some(local.ty.clone());
        }
    }
    if let Some(scope) = snap.ctx.modules.get(&mod_id)
        && let Some(&ml_def) = scope.values.get(ident)
        && let Some(ml) = snap.ctx.module_lets.get(&ml_def)
    {
        return Some(ml.ty.clone());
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
        .or_else(|| WellKnown::from_def_id(sig.def_id).and_then(well_known_doc))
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
        let same_mod = st.module_id == caller_mod;
        let label = format_struct_init_sig(&snap.ctx, st, caller_mod);
        let params: Vec<ParameterInformation> = st
            .fields
            .iter()
            .filter(|f| same_mod || f.vis.is_pub())
            .map(|f| {
                let def_suffix = if f.default_expr.is_some() || f.default_const.is_some() {
                    " = ..."
                } else {
                    ""
                };
                ParameterInformation {
                    label: format!("{}: {}{def_suffix}", f.name, snap.ctx.display_ty(&f.ty)),
                    documentation: snap.doc_for_span(f.span).map(MarkupContent::markdown),
                }
            })
            .collect();
        out.push(SignatureInformation {
            label,
            documentation: snap.doc_for_span(st.span).map(MarkupContent::markdown),
            parameters: Some(params),
            active_parameter: None,
        });
    }
    // Synthesized class init (module-private).
    if let Some(cl) = snap.ctx.classes.get(&type_def)
        && cl.synthesized_init.is_some()
        && cl.module_id == caller_mod
    {
        let params: Vec<ParameterInformation> = cl
            .fields
            .iter()
            .map(|f| ParameterInformation {
                label: format!("{}: {}", f.name, snap.ctx.display_ty(&f.ty)),
                documentation: snap.doc_for_span(f.span).map(MarkupContent::markdown),
            })
            .collect();
        let param_list: Vec<&str> = params.iter().map(|p| p.label.as_str()).collect();
        out.push(SignatureInformation {
            label: format!("init({}) -> {}", param_list.join(", "), cl.name),
            documentation: snap.doc_for_span(cl.span).map(MarkupContent::markdown),
            parameters: Some(params),
            active_parameter: None,
        });
    }
}

fn collect_static_or_enum_sigs(
    snap: &AnalysisSnapshot,
    caller_mod: ModuleId,
    type_def: finch_sema::DefId,
    member_name: &str,
    out: &mut Vec<SignatureInformation>,
) {
    if let Some(en) = snap.ctx.enums.get(&type_def)
        && let Some(case) = en.cases.iter().find(|c| c.name == member_name)
    {
        out.push(enum_case_signature(&snap.ctx, snap, &en.name, case));
    }
    if let Some(methods) = snap.ctx.inherent_methods.get(&type_def) {
        for &m_id in methods {
            if let Some(sig) = snap.ctx.funcs.get(&m_id)
                && sig.is_static
                && sig.name == member_name
                && is_visible_from(sig.vis, sig.module_id, caller_mod)
            {
                out.push(func_sig_to_signature_info(snap, sig));
            }
        }
    }
}

fn collect_method_sigs_on_ty(
    snap: &AnalysisSnapshot,
    caller_mod: ModuleId,
    recv_ty: &Ty,
    method_name: &str,
    out: &mut Vec<SignatureInformation>,
) {
    if let Some(def_id) = recv_ty.nominal_def() {
        // Synthesized `copy(...)` on structs.
        if method_name == "copy"
            && let Some(st) = snap.ctx.structs.get(&def_id)
            && let Some(ops) = &st.synthesized_ops
            && is_visible_from(ops.vis, st.module_id, caller_mod)
        {
            let same_mod = st.module_id == caller_mod;
            let label = format_struct_copy_sig(&snap.ctx, st, caller_mod);
            let params: Vec<ParameterInformation> = st
                .fields
                .iter()
                .filter(|f| same_mod || f.vis.is_pub())
                .map(|f| ParameterInformation {
                    label: format!("{}: {} = ...", f.name, snap.ctx.display_ty(&f.ty)),
                    documentation: snap.doc_for_span(f.span).map(MarkupContent::markdown),
                })
                .collect();
            out.push(SignatureInformation {
                label,
                documentation: Some(MarkupContent::markdown(
                    "Synthesized struct copy operation.",
                )),
                parameters: Some(params),
                active_parameter: None,
            });
        }

        // Inherent methods.
        if let Some(methods) = snap.ctx.inherent_methods.get(&def_id) {
            for &m_id in methods {
                if let Some(sig) = snap.ctx.funcs.get(&m_id)
                    && !sig.is_static
                    && sig.name == method_name
                    && is_visible_from(sig.vis, sig.module_id, caller_mod)
                {
                    out.push(func_sig_to_signature_info(snap, sig));
                }
            }
        }

        // Trait conformance methods.
        for conf in &snap.ctx.conformances {
            if conf.target_ty.nominal_def() == Some(def_id) {
                for &m_id in conf.method_impls.values() {
                    if let Some(sig) = snap.ctx.funcs.get(&m_id)
                        && !sig.is_static
                        && sig.name == method_name
                    {
                        out.push(func_sig_to_signature_info(snap, sig));
                    }
                }
            }
        }
    }

    if let Some(key) = builtin_method_key(recv_ty)
        && let Some(methods) = snap.ctx.builtin_methods.get(key)
    {
        for &m_id in methods {
            if let Some(sig) = snap.ctx.funcs.get(&m_id)
                && !sig.is_static
                && sig.name == method_name
            {
                out.push(func_sig_to_signature_info(snap, sig));
            }
        }
    }
}

fn collect_leading_dot_case_sigs(
    snap: &AnalysisSnapshot,
    mod_id: ModuleId,
    case_name: &str,
    out: &mut Vec<SignatureInformation>,
) {
    for wk in [WellKnown::Result, WellKnown::Optional, WellKnown::Field] {
        if let Some(en) = snap.ctx.enums.get(&wk.def_id())
            && let Some(case) = en.cases.iter().find(|c| c.name == case_name)
        {
            out.push(enum_case_signature(&snap.ctx, snap, &en.name, case));
        }
    }
    if let Some(scope) = snap.ctx.modules.get(&mod_id) {
        for &def_id in scope.types.values() {
            if let Some(en) = snap.ctx.enums.get(&def_id)
                && let Some(case) = en.cases.iter().find(|c| c.name == case_name)
            {
                out.push(enum_case_signature(&snap.ctx, snap, &en.name, case));
            }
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
        documentation: snap.doc_for_span(case.span).map(MarkupContent::markdown),
        parameters: Some(params),
        active_parameter: None,
    }
}
