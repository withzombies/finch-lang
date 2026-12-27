//! Ordered-label callable identity resolution, default-argument overlap detection,
//! prelude coexistence/ambiguity diagnostics, and stdlib/FFI suggestions
//! (`guide/src/functions-and-closures.md`, `guide/src/stdlib/prelude.md`, `guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

mod labels;
use labels::first_label_fault;
pub(crate) use labels::{LabelSlot, match_label_slots};

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, Span};

use finch_syntax::ast::{CallArg, DeclKind, TypeKind, Visibility};

use crate::collect::{FuncSig, SemaContext};
use crate::hints::{self, WithHint};
use crate::ids::{CallableKey, DefId, ModuleId, PackageId};
use crate::module_loader::{STDLIB_MODULES, embedded_stdlib_sources};

#[derive(Default)]
struct StdlibExports {
    funcs: HashMap<String, &'static str>,
    types: HashMap<String, &'static str>,
    module_funcs: HashMap<&'static str, HashSet<String>>,
    module_types: HashMap<&'static str, HashSet<String>>,
}

fn stdlib_exports() -> &'static StdlibExports {
    static EXPORTS: OnceLock<StdlibExports> = OnceLock::new();
    EXPORTS.get_or_init(|| {
        let mut index = StdlibExports::default();
        let target = finch_syntax::TargetEnv::new("macOS", "arm64");
        for &(mod_name, std_mid) in STDLIB_MODULES {
            let Some((_, files)) = embedded_stdlib_sources(std_mid) else {
                continue;
            };
            for &(path, src) in files {
                if path.ends_with("_tests.finch") {
                    continue;
                }
                let mut bag = DiagnosticBag::new();
                let sf = finch_syntax::parse_with_target(FileId::DUMMY, src, target, &mut bag);
                for decl in &sf.decls {
                    match &decl.kind {
                        DeclKind::Func(f) if matches!(f.vis, Visibility::Pub(_)) && !f.is_test => {
                            index.funcs.entry(f.name.name.clone()).or_insert(mod_name);
                            index
                                .module_funcs
                                .entry(mod_name)
                                .or_default()
                                .insert(f.name.name.clone());
                        }
                        DeclKind::Struct(s) if matches!(s.vis, Visibility::Pub(_)) => {
                            index.types.entry(s.name.name.clone()).or_insert(mod_name);
                            index
                                .module_types
                                .entry(mod_name)
                                .or_default()
                                .insert(s.name.name.clone());
                        }
                        DeclKind::Class(c) if matches!(c.vis, Visibility::Pub(_)) => {
                            index.types.entry(c.name.name.clone()).or_insert(mod_name);
                            index
                                .module_types
                                .entry(mod_name)
                                .or_default()
                                .insert(c.name.name.clone());
                        }
                        DeclKind::Enum(e) if matches!(e.vis, Visibility::Pub(_)) => {
                            index.types.entry(e.name.name.clone()).or_insert(mod_name);
                            index
                                .module_types
                                .entry(mod_name)
                                .or_default()
                                .insert(e.name.name.clone());
                        }
                        DeclKind::Trait(t) if matches!(t.vis, Visibility::Pub(_)) => {
                            index.types.entry(t.name.name.clone()).or_insert(mod_name);
                            index
                                .module_types
                                .entry(mod_name)
                                .or_default()
                                .insert(t.name.name.clone());
                        }
                        DeclKind::TypeAlias(ta) if matches!(ta.vis, Visibility::Pub(_)) => {
                            index
                                .module_types
                                .entry(mod_name)
                                .or_default()
                                .insert(ta.name.name.clone());
                            // Prefer canonical modules over cross-module re-export aliases
                            // (such as `pub typealias WriteMode = fs.WriteMode`).
                            let is_reexport = matches!(
                                &ta.target.kind,
                                TypeKind::Path { segments }
                                    if segments.len() == 2
                                        && segments[1].name.name == ta.name.name
                            );
                            if !is_reexport {
                                index.types.entry(ta.name.name.clone()).or_insert(mod_name);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        index
    })
}

/// Dynamic lookup for standard library functions and types when referenced
/// unqualified without an import (`guide/src/stdlib/prelude.md#prelude-functions`).
/// Checks loaded `PackageId::STD` module scopes first (skipping re-export aliases),
/// then falls back to the lazy embedded stdlib export index.
pub fn stdlib_import_suggestion(
    ctx: &SemaContext,
    name: &str,
    is_type: bool,
) -> Option<&'static str> {
    for &(mod_name, std_mid) in STDLIB_MODULES {
        let Some(scope) = ctx.modules.get(&std_mid) else {
            continue;
        };
        if scope.package_id != PackageId::STD {
            continue;
        }
        if is_type {
            if let Some(&def_id) = scope.types.get(name)
                && ctx.defs.get(&def_id).is_some_and(|d| d.vis.is_pub())
                && ctx.plain_nominal_alias(def_id) == def_id
            {
                return Some(mod_name);
            }
        } else if scope.funcs_by_base.get(name).is_some_and(|ids| {
            ids.iter()
                .any(|id| ctx.funcs.get(id).is_some_and(|s| s.vis.is_pub()))
        }) {
            return Some(mod_name);
        }
    }
    let exports = stdlib_exports();
    if is_type {
        exports.types.get(name).copied()
    } else {
        exports.funcs.get(name).copied()
    }
}

/// Whether `mod_name` in the standard library exports `name` publicly.
pub(crate) fn stdlib_module_exports(
    ctx: &SemaContext,
    mod_name: &str,
    name: &str,
    is_type: bool,
) -> bool {
    if let Some(&std_mid) = ctx.module_by_name.get(mod_name)
        && let Some(scope) = ctx.modules.get(&std_mid)
        && scope.package_id == PackageId::STD
    {
        let visible = |id: &DefId| ctx.defs.get(id).is_some_and(|d| d.vis.is_pub());
        let found = if is_type {
            scope.types.get(name).is_some_and(visible)
        } else {
            scope
                .funcs_by_base
                .get(name)
                .is_some_and(|ids| ids.iter().any(visible))
        };
        if found {
            return true;
        }
    }
    let exports = stdlib_exports();
    if is_type {
        exports
            .module_types
            .get(mod_name)
            .is_some_and(|set| set.contains(name))
    } else {
        exports
            .module_funcs
            .get(mod_name)
            .is_some_and(|set| set.contains(name))
    }
}

/// Checks every module and inherent `impl` for duplicate `(base_name, labels)`
/// signatures and overlapping callable label sequences created by default arguments
/// or variadics (`guide/src/functions-and-closures.md#labels-are-part-of-the-name-no-type-overloading`).
pub fn check_callable_overlaps(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    // 1. Free functions per module
    for scope in ctx.modules.values() {
        if scope.package_id == PackageId::STD {
            continue;
        }
        for (base_name, defs) in &scope.funcs_by_base {
            check_group_overlaps(ctx, base_name, defs, bag);
        }
    }

    // 2. Inherent methods + synthesized `copy` per nominal type
    for (&nom_def, methods) in &ctx.inherent_methods {
        let mut by_base: HashMap<String, Vec<DefId>> = HashMap::new();
        for &m in methods {
            let f = &ctx.funcs[&m];
            if f.package_id == PackageId::STD {
                continue;
            }
            by_base.entry(f.name.clone()).or_default().push(m);
        }
        // Include synthesized `copy` if present on this struct (`guide/src/structs-and-classes.md#memberwise-construction-and-synthesized-copy`)
        if let Some(s) = ctx.structs.get(&nom_def)
            && let Some(ops) = &s.synthesized_ops
            && by_base.contains_key("copy")
        {
            by_base
                .entry("copy".to_string())
                .or_default()
                .push(ops.copy_def);
        }
        for (base_name, defs) in &by_base {
            check_group_overlaps(ctx, base_name, defs, bag);
        }
    }

    // 3. Explicit initializers per nominal type
    for inits in ctx.explicit_inits.values() {
        check_group_overlaps(ctx, "init", inits, bag);
    }

    // 4. Methods within each trait
    for tinfo in ctx.traits.values() {
        if tinfo.package_id == PackageId::STD {
            continue;
        }
        let mut by_base: HashMap<String, Vec<DefId>> = HashMap::new();
        for &m in &tinfo.methods {
            let f = &ctx.funcs[&m];
            by_base.entry(f.name.clone()).or_default().push(m);
        }
        for (base_name, defs) in &by_base {
            check_group_overlaps(ctx, base_name, defs, bag);
        }
    }
}

fn check_group_overlaps(
    ctx: &SemaContext,
    base_name: &str,
    defs: &[DefId],
    bag: &mut DiagnosticBag,
) {
    if defs.len() < 2 {
        return;
    }

    let mut seen = HashSet::new();
    let signatures: Vec<_> = defs
        .iter()
        .filter(|id| seen.insert(**id))
        .map(|id| &ctx.funcs[id])
        .collect();
    let slots: Vec<_> = signatures
        .iter()
        .map(|sig| sig.params.iter().map(LabelSlot::from).collect())
        .collect();
    labels::overlaps(&slots, |first, current, witness| {
        let prev_sig = signatures[first];
        let sig = signatures[current];
        let msg = if prev_sig.callable_key == sig.callable_key {
            format!(
                "duplicate declaration of `{}` (overloading by type or `where` clause is not allowed)",
                sig.callable_key
            )
        } else {
            let overlap_key = CallableKey::new(
                base_name,
                witness.iter().map(|s| s.map(str::to_owned)).collect(),
            );
            format!(
                "callable `{}` overlaps with `{}` on label sequence `{overlap_key}`",
                sig.callable_key, prev_sig.callable_key
            )
        };
        bag.emit(
            Diagnostic::error(msg)
                .with_code("E0230")
                .with_primary_label(sig.span, "conflicting declaration here")
                .with_secondary_label(prev_sig.span, "previous declaration here"),
        );
    });
}

/// Checks whether a given ordered list of call-site argument labels matches `sig`,
/// accounting for default arguments and final variadic parameters.
///
/// Returns `Some(param_indices)` mapping each argument index to its corresponding
/// parameter index in `sig.params`, or `None` if the label sequence does not match.
pub fn match_call_labels(sig: &FuncSig, arg_labels: &[Option<String>]) -> Option<Vec<usize>> {
    let mut indices = vec![0; arg_labels.len()];
    match_label_slots(
        sig.params.len(),
        |i| LabelSlot::from(&sig.params[i]),
        arg_labels,
        &mut indices,
    )
    .then_some(indices)
}

/// Only the first closure outside the parentheses can omit its label.
/// Preserve the distinction between `read { ... }` and `read({ ... })`.
/// A defaulted parameter before the closure may have been skipped.
pub(crate) fn match_call_arguments(
    sig: &FuncSig,
    labels: &[Option<String>],
    args: &[CallArg],
) -> Option<Vec<usize>> {
    if sig.callable_key.is_property {
        return None;
    }
    match_arguments(
        sig.params.len(),
        |i| LabelSlot::from(&sig.params[i]),
        |i| matches!(sig.params[i].ty, crate::ty::Ty::Fn { .. }),
        labels,
        args,
    )
}

/// The same rules for parameters and for the values of an enum case.
pub(crate) fn match_arguments<'a>(
    count: usize,
    slot: impl Fn(usize) -> LabelSlot<'a>,
    is_function: impl Fn(usize) -> bool,
    labels: &[Option<String>],
    args: &[CallArg],
) -> Option<Vec<usize>> {
    let mut indices = vec![0; labels.len()];
    if match_label_slots(count, &slot, labels, &mut indices) {
        return Some(indices);
    }
    let first = args.iter().position(|arg| arg.is_trailing_closure)?;
    if labels.get(first)?.is_some() {
        return None;
    }
    for pi in first..count {
        if slot(pi).label.is_none() || !is_function(pi) {
            continue;
        }
        if match_label_slots(
            count,
            |i| {
                let mut slot = slot(i);
                if i == pi {
                    slot.label = None;
                }
                slot
            },
            labels,
            &mut indices,
        ) && indices[first] == pi
        {
            return Some(indices);
        }
    }
    None
}

/// Resolution result for a free function call (`foo(a: 1)` or `mod.foo(a: 1)`).
#[derive(Debug, Clone)]
pub enum FreeCallResolution {
    Resolved {
        def_id: DefId,
        param_mapping: Vec<usize>,
    },
    Error,
}

/// Resolves an unqualified call `base_name(arg_labels...)` in `mid` against local
/// module declarations and the Finch prelude (`guide/src/stdlib/prelude.md#prelude-functions`).
pub fn resolve_unqualified_call(
    ctx: &mut SemaContext,
    mid: ModuleId,
    base_name: &str,
    arg_labels: &[Option<String>],
    call_span: Span,
    args: &[CallArg],
    bag: &mut DiagnosticBag,
) -> FreeCallResolution {
    let mut local_matches: Vec<(DefId, Vec<usize>)> = Vec::new();
    let mut prelude_matches: Vec<(DefId, Vec<usize>)> = Vec::new();
    let mut local_candidates: Vec<DefId> = Vec::new();
    let mut prelude_candidates: Vec<DefId> = Vec::new();

    if let Some(m) = ctx.modules.get(&mid)
        && let Some(defs) = m.funcs_by_base.get(base_name)
    {
        for &d in defs {
            local_candidates.push(d);
            if let Some(mapping) = match_call_arguments(&ctx.funcs[&d], arg_labels, args) {
                local_matches.push((d, mapping));
            }
        }
    }

    let prelude_defs: Vec<DefId> = ctx
        .modules
        .get(&ModuleId::PRELUDE)
        .and_then(|pm| pm.funcs_by_base.get(base_name))
        .cloned()
        .unwrap_or_default();
    if !prelude_defs.is_empty() {
        if let Some(m) = ctx.modules.get_mut(&mid) {
            m.consulted_prelude.insert(base_name.to_string());
        }
        for d in prelude_defs {
            prelude_candidates.push(d);
            if let Some(mapping) = match_call_arguments(&ctx.funcs[&d], arg_labels, args) {
                prelude_matches.push((d, mapping));
            }
        }
    }

    // Ambiguous collision between local declaration and prelude (`guide/src/stdlib/prelude.md`)!
    if !local_matches.is_empty() && !prelude_matches.is_empty() {
        let local_def = local_matches[0].0;
        let local_sig = &ctx.funcs[&local_def];
        let prelude_def = prelude_matches[0].0;
        let prelude_sig = &ctx.funcs[&prelude_def];
        bag.emit(
            Diagnostic::error(format!(
                "ambiguous call to `{}`: local declaration conflicts with prelude `{}`",
                local_sig.callable_key, prelude_sig.callable_key
            ))
            .with_code("E0231")
            .with_primary_label(
                call_span,
                "ambiguous call between local function and prelude",
            )
            .with_secondary_label(local_sig.span, "local function declared here")
            .with_help("rename the local function or change its external argument labels"),
        );
        return FreeCallResolution::Error;
    }

    if local_matches.len() == 1 {
        let (def_id, param_mapping) = local_matches.remove(0);
        return FreeCallResolution::Resolved {
            def_id,
            param_mapping,
        };
    }

    if prelude_matches.len() == 1 {
        let (def_id, param_mapping) = prelude_matches.remove(0);
        return FreeCallResolution::Resolved {
            def_id,
            param_mapping,
        };
    }

    if local_matches.len() > 1 || prelude_matches.len() > 1 {
        bag.emit(
            Diagnostic::error(format!(
                "ambiguous call to `{}`",
                CallableKey::new(base_name, arg_labels.to_vec())
            ))
            .with_code("E0231")
            .with_primary_label(call_span, "multiple declarations match these labels"),
        );
        return FreeCallResolution::Error;
    }

    // Check imported standard library modules (`PackageId::STD`) for public functions.
    let mut std_matches: Vec<(String, DefId, Vec<usize>)> = Vec::new();
    let mut std_candidates: Vec<DefId> = Vec::new();
    if let Some(imports) = ctx.modules.get(&mid).map(|m| m.imports.clone()) {
        for imp_mid in imports {
            if imp_mid == mid || imp_mid == ModuleId::PRELUDE {
                continue;
            }
            let Some(imp_scope) = ctx.modules.get(&imp_mid) else {
                continue;
            };
            if imp_scope.package_id != PackageId::STD {
                continue;
            }
            if let Some(defs) = imp_scope.funcs_by_base.get(base_name) {
                for &d in defs {
                    let sig = &ctx.funcs[&d];
                    if !sig.vis.is_pub() {
                        continue;
                    }
                    if !std_candidates.contains(&d) {
                        std_candidates.push(d);
                    }
                    if let Some(mapping) = match_call_arguments(sig, arg_labels, args)
                        && !std_matches.iter().any(|(_, existing, _)| *existing == d)
                    {
                        std_matches.push((imp_scope.name.clone(), d, mapping));
                    }
                }
            }
        }
    }

    if std_matches.len() == 1 {
        let (_, def_id, param_mapping) = std_matches.remove(0);
        return FreeCallResolution::Resolved {
            def_id,
            param_mapping,
        };
    }

    if std_matches.len() > 1 {
        let quals: Vec<String> = std_matches
            .iter()
            .map(|(m, _, _)| format!("`{m}.{base_name}`"))
            .collect();
        bag.emit(
            Diagnostic::error(format!(
                "ambiguous call to `{}`: matches multiple imported standard modules ({})",
                CallableKey::new(base_name, arg_labels.to_vec()),
                quals.join(", ")
            ))
            .with_code("E0231")
            .with_primary_label(call_span, "multiple imported stdlib declarations match")
            .with_help(format!("qualify the call as {}", quals.join(" or "))),
        );
        return FreeCallResolution::Error;
    }

    // No label match found — check if candidates with the same base name exist.
    let mut all_cands = local_candidates;
    all_cands.extend(prelude_candidates);
    all_cands.extend(std_candidates);
    if !all_cands.is_empty() {
        emit_label_mismatch(ctx, base_name, arg_labels, call_span, args, &all_cands, bag);
        return FreeCallResolution::Error;
    }

    // Check special diagnostics for freestanding `spawn` or known unimported stdlib names.
    if base_name == "spawn" {
        bag.emit(
            Diagnostic::error("freestanding `spawn` is not allowed in Finch")
                .with_code("E0232")
                .with_primary_label(call_span, "tasks must belong to an explicit scope")
                .with_help("use `withScope { scope in scope.spawn { ... } }` or `par let`"),
        );
        return FreeCallResolution::Error;
    }

    if let Some(diag) = ctx
        .test_file_item_error(mid, base_name, call_span)
        .or_else(|| ctx.test_std_item_error(mid, base_name, call_span, false))
    {
        bag.emit(diag);
        return FreeCallResolution::Error;
    }
    // Point at the one file that disabled the directory's private builtins.
    // Ordinary spelling mistakes and other modules' symbols still get E0233.
    if let Some((file, owners)) = ctx
        .modules
        .get(&mid)
        .and_then(|m| m.unlisted_source.as_ref())
        && let Some(decl) = finch_abi::builtins::lookup_symbol(base_name)
        && decl.modules.iter().any(|m| owners.contains(m))
    {
        if !bag
            .diagnostics()
            .iter()
            .any(|d| d.code.is_some_and(|c| c.0 == "E0205"))
        {
            bag.emit(
                Diagnostic::error("this compiler does not list the file in its standard library manifest")
                    .with_code("E0205")
                    .with_primary_label(Span::from_offsets(*file, 0, 0), "unlisted standard library source")
                    .with_secondary_label(call_span, format!("private function `{base_name}` is unavailable"))
                    .with_note("An unlisted file prevents the directory from using private runtime declarations.")
                    .with_help("Check crates/finch-sema/src/module_loader/standard_sources.rs, then rebuild with `cargo build --release -p finchc -p finch-rt` and run `target/release/finchc`."),
            );
        }
        return FreeCallResolution::Error;
    }
    if let Some(mod_name) = stdlib_import_suggestion(ctx, base_name, false) {
        bag.emit(
            Diagnostic::error(format!("cannot find function `{base_name}` in this scope"))
                .with_code("E0233")
                .with_primary_label(call_span, "not found in scope")
                .with_help(format!(
                    "add `import {mod_name}` and call `{mod_name}.{base_name}`"
                )),
        );
        return FreeCallResolution::Error;
    }

    bag.emit(
        Diagnostic::error(format!("cannot find function `{base_name}` in this scope"))
            .with_code("E0233")
            .with_primary_label(call_span, "undefined function")
            .with_hint(hints::function(base_name).or_else(|| hints::value(base_name))),
    );
    FreeCallResolution::Error
}

/// Resolves a module-qualified call `mod_name.base_name(arg_labels...)` from `caller_mid`.
#[allow(clippy::too_many_arguments)]
pub fn resolve_qualified_call(
    ctx: &SemaContext,
    caller_mid: ModuleId,
    target_mid: ModuleId,
    mod_name: &str,
    base_name: &str,
    arg_labels: &[Option<String>],
    call_span: Span,
    args: &[CallArg],
    bag: &mut DiagnosticBag,
) -> FreeCallResolution {
    let Some(scope) = ctx.modules.get(&target_mid) else {
        return FreeCallResolution::Error;
    };

    if let Some(defs) = scope.funcs_by_base.get(base_name) {
        let mut matched = Vec::new();
        for &d in defs {
            if let Some(mapping) = match_call_arguments(&ctx.funcs[&d], arg_labels, args) {
                matched.push((d, mapping));
            }
        }
        if matched.len() == 1 {
            let (def_id, param_mapping) = matched.remove(0);
            let sig = &ctx.funcs[&def_id];
            if !sig.vis.is_pub() && !ctx.shares_private(caller_mid, target_mid) {
                use finch_abi::builtins::BuiltinId;
                let mut diag = Diagnostic::error(format!(
                    "function `{mod_name}.{}` is private to module `{mod_name}`",
                    sig.callable_key
                ))
                .with_code("E0234")
                .with_primary_label(call_span, "private function cannot be called here");
                match ctx.runtime_builtins.get(&def_id) {
                    Some(BuiltinId::rt_bignum_parse_radix) => {
                        diag = diag.with_help("use `BigUInt.parseRadix(_:radix:)`")
                    }
                    Some(BuiltinId::rt_bignum_format_radix) => {
                        diag = diag.with_help("use `BigUInt.toRadixString(_:)`")
                    }
                    Some(_) => {}
                    None => diag = diag.with_secondary_label(sig.span, "declared private here"),
                }
                bag.emit(diag);
                return FreeCallResolution::Error;
            }
            return FreeCallResolution::Resolved {
                def_id,
                param_mapping,
            };
        }
        if matched.len() > 1 {
            bag.emit(
                Diagnostic::error(format!("ambiguous call to `{mod_name}.{base_name}`"))
                    .with_code("E0231")
                    .with_primary_label(
                        call_span,
                        "more than one declaration accepts these arguments",
                    )
                    .with_help("pass the closure inside the parentheses with its argument label"),
            );
            return FreeCallResolution::Error;
        }
        if matched.is_empty() {
            emit_label_mismatch(ctx, base_name, arg_labels, call_span, args, defs, bag);
            return FreeCallResolution::Error;
        }
    }

    // Check unselected Rust binding hints (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`)!
    if let Some(hint) = scope
        .unselected_hints
        .iter()
        .find(|h| h.owner_type.is_none() && h.finch_name == base_name)
    {
        bag.emit(
            Diagnostic::error(format!(
                "function `{mod_name}.{base_name}` is not exported by Rust dependency `{mod_name}`"
            ))
            .with_code("E0235")
            .with_primary_label(call_span, "not in `[rust.<pkg>].exports`")
            .with_help(hint.suggestion.clone()),
        );
        return FreeCallResolution::Error;
    }

    let error = ctx.test_file_item_error(target_mid, base_name, call_span);
    bag.emit(error.unwrap_or_else(|| {
        Diagnostic::error(format!("module `{mod_name}` has no function `{base_name}`"))
            .with_code("E0233")
            .with_primary_label(call_span, "not found in module")
    }));
    FreeCallResolution::Error
}

/// One form that a call could have taken: its selector, its parameters and
/// where it is declared.
pub(crate) struct LabelForm<'a> {
    pub(crate) key: CallableKey,
    pub(crate) slots: Vec<LabelSlot<'a>>,
    pub(crate) span: Span,
}

impl<'a> From<&'a FuncSig> for LabelForm<'a> {
    fn from(sig: &'a FuncSig) -> Self {
        Self {
            key: sig.callable_key.clone(),
            slots: sig.params.iter().map(LabelSlot::from).collect(),
            span: sig.span,
        }
    }
}

/// Emits a precise label/arity mismatch diagnostic pointing at the offending argument
/// and showing the candidate declaration(s) (`guide/src/functions-and-closures.md`).
pub fn emit_label_mismatch(
    ctx: &SemaContext,
    base_name: &str,
    arg_labels: &[Option<String>],
    call_span: Span,
    args: &[CallArg],
    candidates: &[DefId],
    bag: &mut DiagnosticBag,
) {
    let forms: Vec<_> = candidates
        .iter()
        .map(|d| LabelForm::from(&ctx.funcs[d]))
        .collect();
    emit_label_form_mismatch(base_name, arg_labels, call_span, args, &forms, bag);
}

/// The same report for forms that are not whole declarations, such as a
/// generated initializer without the fields its caller cannot see.
pub(crate) fn emit_label_form_mismatch(
    base_name: &str,
    arg_labels: &[Option<String>],
    call_span: Span,
    args: &[CallArg],
    forms: &[LabelForm<'_>],
    bag: &mut DiagnosticBag,
) {
    let declared = |diag: Diagnostic| match forms.first() {
        Some(first) if !first.span.is_dummy() => {
            diag.with_secondary_label(first.span, format!("declaration `{}` is here", first.key))
        }
        _ => diag,
    };
    let hint = hints::labels(base_name, arg_labels.len());

    let actual_key = CallableKey::new(base_name, arg_labels.to_vec());
    let cand_names: Vec<String> = forms.iter().map(|f| f.key.selector_string()).collect();

    // With a single candidate, name the argument or the parameter at fault.
    let mut bad_span = call_span;
    let mut detail = format!("expected {}, found `{actual_key}`", cand_names.join(" or "));
    let fault = match forms {
        [form] => first_label_fault(&form.slots, arg_labels),
        _ => (arg_labels.len(), None),
    };
    if let (i, None) = fault
        && let Some(arg) = args.get(i)
    {
        // No parameter is left for this argument.
        bad_span = arg.span;
    }
    if let (i, Some(p)) = fault {
        match (p.label, arg_labels.get(i)) {
            (Some(label), None) => {
                let diag = Diagnostic::error(format!(
                    "missing required argument `{label}:` in call to `{base_name}`: {detail}"
                ))
                .with_code("E0236")
                .with_primary_label(call_span, format!("missing `{label}:`"))
                .with_hint(hint);
                bag.emit(declared(diag));
                return;
            }
            (None, None) => {}
            (expected, Some(got)) => {
                if let Some(arg) = args.get(i) {
                    bad_span = arg.span;
                }
                detail = match (expected, got) {
                    (Some(exp), None) => format!("missing argument label `{exp}:`"),
                    (Some(exp), Some(act)) => {
                        format!("expected argument label `{exp}:`, found `{act}:`")
                    }
                    (None, Some(act)) => {
                        format!("unexpected argument label `{act}:` for unlabeled parameter `_`")
                    }
                    (None, None) => detail,
                };
            }
        }
    }

    let diag = Diagnostic::error(format!(
        "incorrect argument labels in call to `{base_name}`: {detail}"
    ))
    .with_code("E0236")
    .with_primary_label(bad_span, detail)
    .with_hint(hint);
    bag.emit(declared(diag));
}

/// Resolves a method/function selector (`scoped(_:onExit:)`, `cache.lookup(for:)`)
/// to its unique matching [`DefId`].
pub fn resolve_selector_in_list(
    ctx: &SemaContext,
    candidates: &[DefId],
    labels: &[Option<String>],
) -> Option<DefId> {
    candidates
        .iter()
        .copied()
        .find(|&d| ctx.funcs[&d].callable_key.labels == labels)
}
