//! Shared receiver type recovery and member/method resolution for
//! `textDocument/completion` and `textDocument/signatureHelp`.

use finch_diagnostics::FileId;
use finch_sema::collect::{EnumCaseInfo, FuncSig, SemaContext, StructInfo};
use finch_sema::{DefId, IntKind, ModuleId, Ty};

use crate::analysis::{
    builtin_method_key, hir_ty_at_offset, is_ident_continue, is_visible_from, lookup_ident_ty,
    receiver_end,
};
use crate::workspace::{AnalysisSnapshot, Workspace};

/// How to blank out the incomplete suffix starting at `dot_offset` when probing
/// receiver expression types via [`Workspace::probe_with_patched_text`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiverPatchMode {
    /// Blank out `.` (or `?.`), horizontal whitespace, and `prefix_len` identifier bytes.
    DotPrefix { prefix_len: usize },
    /// Blank out from `dot_offset` through the end of the current line (for unclosed calls).
    ToLineEnd,
}

/// Shared editor context for resolving the type of a receiver expression before `.` or `?.`.
pub(crate) struct ReceiverQuery<'a> {
    pub workspace: &'a Workspace,
    pub snap: &'a AnalysisSnapshot,
    pub last_good: Option<&'a AnalysisSnapshot>,
    pub uri: &'a str,
    pub text: &'a str,
    pub file_id: Option<FileId>,
    pub mod_id: ModuleId,
}

/// Origin category of a resolved instance method on a receiver type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MethodSource {
    Inherent,
    Conformance,
    Builtin,
}

/// Extracts a valid trailing identifier immediately preceding `offset` (ignoring
/// horizontal whitespace and rejecting numeric tokens like `42`).
pub(crate) fn trailing_ident_before(text: &str, offset: usize) -> Option<String> {
    let before = text.get(..offset)?.trim_end_matches([' ', '\t']);
    let bytes = before.as_bytes();
    let &last = bytes.last()?;
    if !is_ident_continue(last) {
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

/// Returns `true` if the non-whitespace character before `dot_offset` terminates
/// a receiver expression (as opposed to a leading-dot enum shorthand `.case`).
pub(crate) fn has_receiver_before_dot(text: &str, dot_offset: usize) -> bool {
    let Some(before) = text.get(..dot_offset) else {
        return false;
    };
    let trimmed = before.trim_end_matches([' ', '\t']);
    trimmed
        .as_bytes()
        .last()
        .is_some_and(|&b| is_ident_continue(b) || matches!(b, b')' | b']' | b'"' | b'?' | b'!'))
}

/// Given `... mod_name.TypeName.` where `dot_offset` points at the trailing `.` (or `?.`),
/// returns `Some("mod_name")`.
pub(crate) fn preceding_dot_ident_before_recv(
    text: &str,
    dot_offset: usize,
    recv_len: usize,
) -> Option<&str> {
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

/// Resolves the semantic [`Ty`] of the receiver expression preceding `dot_offset`
/// using the 3-step fallback:
/// 1. Current snapshot HIR at `receiver_end`.
/// 2. Transient patched-source probe via [`Workspace::probe_with_patched_text`].
/// 3. Simple identifier lookup in current or `last_good` enclosing function/module.
pub(crate) fn resolve_receiver_ty(
    query: &ReceiverQuery<'_>,
    dot_offset: usize,
    simple_ident: Option<&str>,
    patch_mode: ReceiverPatchMode,
) -> Option<Ty> {
    let probe_pos = receiver_end(query.text, dot_offset);

    // Step 1: Current snapshot HIR at the receiver's end.
    if let Some(fid) = query.file_id
        && let Some(ty) = hir_ty_at_offset(query.snap, fid, probe_pos)
    {
        return Some(ty);
    }

    // Step 2: Patch out the incomplete `.` / call suffix with equal-length spaces
    // so the receiver expression parses and type-checks cleanly.
    if let Some(patched) = build_patched_receiver_source(query.text, dot_offset, patch_mode)
        && let Some(patched_snap) = query.workspace.probe_with_patched_text(query.uri, patched)
        && let Some(fid) = patched_snap.file_id_for_uri(query.uri)
        && let Some(ty) = hir_ty_at_offset(&patched_snap, fid, probe_pos)
    {
        return Some(ty);
    }

    // Step 3: Look up simple receiver identifier in current or `last_good` function/module.
    if let Some(ident) = simple_ident {
        if let Some(fid) = query.file_id
            && let Some(ty) = lookup_ident_ty(query.snap, fid, query.mod_id, probe_pos, ident)
        {
            return Some(ty);
        }
        if let Some(lg) = query.last_good
            && let Some(lg_fid) = lg.file_id_for_uri(query.uri)
        {
            let lg_mod = lg.module_for_file(lg_fid).unwrap_or(lg.ctx.root_module);
            if let Some(ty) = lookup_ident_ty(lg, lg_fid, lg_mod, probe_pos, ident) {
                return Some(ty);
            }
        }
    }

    None
}

fn build_patched_receiver_source(
    text: &str,
    dot_offset: usize,
    mode: ReceiverPatchMode,
) -> Option<String> {
    let bytes = text.as_bytes();
    let start = dot_offset;
    let first = *bytes.get(start)?;
    if first != b'.' && first != b'?' {
        return None;
    }

    let end = match mode {
        ReceiverPatchMode::DotPrefix { prefix_len } => {
            let mut cur = start;
            if bytes.get(cur) == Some(&b'?') {
                cur += 1;
            }
            if bytes.get(cur) == Some(&b'.') {
                cur += 1;
            }
            while bytes.get(cur).is_some_and(|b| matches!(b, b' ' | b'\t')) {
                cur += 1;
            }
            (cur + prefix_len).min(bytes.len())
        }
        ReceiverPatchMode::ToLineEnd => text
            .get(start..)
            .and_then(|rest| rest.find('\n').map(|i| start + i))
            .unwrap_or(bytes.len()),
    };

    if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
        return None;
    }

    // Replace `[start..end]` with equal-length spaces to preserve all earlier byte offsets.
    let mut patched = String::with_capacity(text.len());
    patched.push_str(text.get(..start)?);
    for _ in start..end {
        patched.push(' ');
    }
    patched.push_str(text.get(end..)?);
    Some(patched)
}

/// Unwraps `Ty::Optional(T)` -> `T` when accessed through optional chaining (`?.`).
pub(crate) fn unwrap_optional_chain_ty(ty: Ty, is_optional_chain: bool) -> Ty {
    if is_optional_chain {
        match ty {
            Ty::Optional(inner) => *inner,
            other => other,
        }
    } else {
        ty
    }
}

/// Checks whether an extension/inherent method defined in `method_mod` is in scope
/// from `caller_mod` (enforcing `import ranges` visibility for `ModuleId::STD_RANGES`).
pub(crate) fn method_module_visible(
    ctx: &SemaContext,
    caller_mod: ModuleId,
    in_test: bool,
    owner_def: DefId,
    method_mod: ModuleId,
) -> bool {
    method_mod != ModuleId::STD_RANGES
        || ctx.def_module(owner_def) == Some(ModuleId::STD_RANGES)
        || caller_mod == ModuleId::STD_RANGES
        || ctx.modules.get(&caller_mod).is_some_and(|home| {
            home.imports.contains(&ModuleId::STD_RANGES)
                || in_test && home.test_imports.contains(&ModuleId::STD_RANGES)
        })
}

/// Returns the [`StructInfo`] of `receiver_ty` if it has a visible synthesized `copy(...)` method.
pub(crate) fn visible_synthesized_copy<'a>(
    ctx: &'a SemaContext,
    receiver_ty: &Ty,
    caller_mod: ModuleId,
) -> Option<&'a StructInfo> {
    let def_id = receiver_ty.nominal_def()?;
    let st = ctx.structs.get(&def_id)?;
    let ops = st.synthesized_ops.as_ref()?;
    is_visible_from(ops.vis, st.module_id, caller_mod).then_some(st)
}

/// Resolves all visible instance methods on `receiver_ty` across:
/// 1. Inherent methods on `receiver_ty`'s nominal `DefId`
/// 2. Trait conformance methods indexed via `AnalysisSnapshot::conformances_for_type` (O(1))
/// 3. Built-in methods on primitive/container types (`String`, `Array`, `Dict`, `Set`, `Int`, ...).
pub(crate) fn instance_methods_on_ty<'a>(
    snap: &'a AnalysisSnapshot,
    caller_mod: ModuleId,
    in_test: bool,
    receiver_ty: &Ty,
    check_head_match: bool,
) -> Vec<(MethodSource, &'a FuncSig)> {
    let ctx = &snap.ctx;
    let mut out = Vec::new();

    if let Some(def_id) = receiver_ty.nominal_def() {
        if let Some(methods) = ctx.inherent_methods.get(&def_id) {
            for &m_id in methods {
                if let Some(sig) = ctx.funcs.get(&m_id)
                    && !sig.is_static
                    && is_visible_from(sig.vis, sig.module_id, caller_mod)
                    && method_module_visible(ctx, caller_mod, in_test, def_id, sig.module_id)
                    && (!check_head_match
                        || sig.owner_ty.as_ref().is_none_or(|head| {
                            finch_sema::traits::match_conformance_head(head, receiver_ty).is_some()
                        }))
                {
                    out.push((MethodSource::Inherent, sig));
                }
            }
        }

        for conf in snap.conformances_for_type(def_id) {
            for &m_id in conf.method_impls.values() {
                if let Some(sig) = ctx.funcs.get(&m_id)
                    && !sig.is_static
                {
                    out.push((MethodSource::Conformance, sig));
                }
            }
        }
    }

    if let Some(key) = builtin_method_key(receiver_ty)
        && let Some(methods) = ctx.builtin_methods.get(key)
    {
        for &m_id in methods {
            if let Some(sig) = ctx.funcs.get(&m_id)
                && !sig.is_static
            {
                out.push((MethodSource::Builtin, sig));
            }
        }
    }

    out
}

/// Returns the enum name and cases for `type_def` if it names an enum.
pub(crate) fn enum_cases_for_type(
    snap: &AnalysisSnapshot,
    type_def: DefId,
) -> Option<(&str, &[EnumCaseInfo])> {
    let en = snap.ctx.enums.get(&type_def)?;
    Some((en.name.as_str(), en.cases.as_slice()))
}

/// Returns visible static inherent methods declared on `type_def`.
pub(crate) fn static_inherent_methods(
    snap: &AnalysisSnapshot,
    caller_mod: ModuleId,
    type_def: DefId,
) -> Vec<&FuncSig> {
    let mut out = Vec::new();
    if let Some(methods) = snap.ctx.inherent_methods.get(&type_def) {
        for &m_id in methods {
            if let Some(sig) = snap.ctx.funcs.get(&m_id)
                && sig.is_static
                && is_visible_from(sig.vis, sig.module_id, caller_mod)
            {
                out.push(sig);
            }
        }
    }
    out
}

/// Returns static built-in methods for primitive/container type name `ident`
/// (`String`, `Float64`, `Set`, `Array`, `Dictionary`/`Map`, and integer types).
pub(crate) fn static_primitive_methods<'a>(
    snap: &'a AnalysisSnapshot,
    ident: &str,
) -> Vec<&'a FuncSig> {
    let bucket = match ident {
        "Dictionary" | "Map" => Some("Dict"),
        "String" | "Float64" | "Set" | "Array" => Some(ident),
        _ if IntKind::from_name(ident).is_some() => Some("Int"),
        _ => None,
    };
    let mut out = Vec::new();
    if let Some(key) = bucket
        && let Some(methods) = snap.ctx.builtin_methods.get(key)
    {
        for &m_id in methods {
            if let Some(sig) = snap.ctx.funcs.get(&m_id)
                && sig.is_static
            {
                out.push(sig);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_ident_rejects_numbers_and_trims_horizontal_whitespace() {
        assert_eq!(trailing_ident_before("user.", 4).as_deref(), Some("user"));
        assert_eq!(trailing_ident_before("user  .", 6).as_deref(), Some("user"));
        assert_eq!(
            trailing_ident_before("_item_2.", 7).as_deref(),
            Some("_item_2")
        );
        assert_eq!(trailing_ident_before("42.", 2), None);
        assert_eq!(trailing_ident_before("foo().", 5), None);
        assert_eq!(trailing_ident_before("", 0), None);
    }

    #[test]
    fn preceding_qualifier_extracts_module_before_qualified_type() {
        let src = "let x = stats.Accumulator.";
        assert_eq!(
            preceding_dot_ident_before_recv(src, src.len() - 1, "Accumulator".len()),
            Some("stats")
        );
        assert_eq!(
            preceding_dot_ident_before_recv("Accumulator.", 11, "Accumulator".len()),
            None
        );
    }
}
