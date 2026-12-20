//! Semantic & syntactic analysis modules powering LSP features.

pub mod completion;
pub mod diagnostics;
pub mod goto;
pub mod hover;
pub mod signature;
pub mod symbols;

use finch_diagnostics::{BytePos, FileId, SourceFile, Span};
use finch_sema::collect::{FuncSig, ParamSig, SemaContext, StructInfo};
use finch_sema::hir::HirCondition;
use finch_sema::{
    CallTarget, DefId, FuncKind, HirBlock, HirExpr, HirExprKind, HirFunction, HirLocal, HirModule,
    HirParam, HirPattern, HirPatternKind, HirStmt, HirStmtKind, LocalId, ModuleId, Ty, TypeFacts,
    Vis, WellKnown,
};
use finch_syntax::ast;

use crate::position::span_to_range;
use crate::protocol::{Location, Range};
use crate::workspace::AnalysisSnapshot;

/// Finch keyword completions, including contextual `actor` and `move`.
pub const FINCH_KEYWORDS: [&str; 36] = [
    "import",
    "pub",
    "func",
    "static",
    "init",
    "struct",
    "class",
    "actor",
    "enum",
    "case",
    "trait",
    "impl",
    "for",
    "associatedtype",
    "typealias",
    "where",
    "let",
    "var",
    "weak",
    "return",
    "if",
    "else",
    "guard",
    "while",
    "in",
    "match",
    "break",
    "continue",
    "par",
    "self",
    "Self",
    "any",
    "move",
    "true",
    "false",
    "nil",
];

/// Use exactly the modules recognized by the resolver, including new libraries.
pub use finch_sema::module_loader::STDLIB_MODULES;

/// Converts a [`Span`] inside `snap` into an LSP [`Location`], if the span belongs
/// to a real registered source file.
pub fn span_to_location(snap: &AnalysisSnapshot, span: Span) -> Option<Location> {
    if span.is_dummy() {
        return None;
    }
    let file = snap.source_map.get(span.file)?;
    let uri = snap.uri_for_file(span.file)?;
    Some(Location {
        uri: uri.to_string(),
        range: span_to_range(file, span),
    })
}

/// Returns the identifier span covering `pos` in `file`, if the cursor is on or
/// immediately adjacent to an identifier token.
pub fn ident_at_offset(file: &SourceFile, pos: BytePos) -> Option<(String, Span)> {
    let src = file.source();
    let bytes = src.as_bytes();
    let len = bytes.len();
    if len == 0 {
        return None;
    }

    let mut idx = pos.to_usize().min(len);
    if idx == len || !is_ident_continue(bytes[idx]) {
        if idx > 0 && is_ident_continue(bytes[idx - 1]) {
            idx -= 1;
        } else {
            return None;
        }
    }

    let mut start = idx;
    while start > 0 && is_ident_continue(bytes[start - 1]) {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < len && is_ident_continue(bytes[end]) {
        end += 1;
    }

    let text = src.get(start..end)?;
    let first = text.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    Some((
        text.to_string(),
        Span::from_offsets(file.id(), start as u32, end as u32),
    ))
}

/// Returns `true` if `b` is a valid ASCII identifier continuation byte.
pub const fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Formats a single [`ParamSig`] in Finch surface syntax (with external label,
/// internal name, type, and default marker).
pub fn format_param_sig(ctx: &SemaContext, p: &ParamSig) -> String {
    let label_part = match &p.ext_label {
        Some(lbl) if lbl == &p.int_name => p.int_name.clone(),
        Some(lbl) => format!("{lbl} {}", p.int_name),
        None => format!("_ {}", p.int_name),
    };
    let ty_str = ctx.display_ty(&p.ty);
    let variadic_suffix = if p.is_variadic { "..." } else { "" };
    let default_suffix = if p.default_expr.is_some() || p.default_const.is_some() {
        " = ..."
    } else {
        ""
    };
    format!("{label_part}: {ty_str}{variadic_suffix}{default_suffix}")
}

/// Formats a complete function/method/initializer signature from [`FuncSig`].
pub fn format_func_sig(ctx: &SemaContext, sig: &FuncSig) -> String {
    let mut out = String::new();
    if sig.is_test {
        out.push_str("@Test\n");
    }
    if sig.vis.is_pub() {
        out.push_str("pub ");
    }
    if sig.is_static {
        out.push_str("static ");
    }

    match sig.kind {
        FuncKind::Init | FuncKind::SynthesizedInit => {
            out.push_str("init");
        }
        _ => {
            out.push_str("func ");
            out.push_str(&sig.name);
        }
    }

    if !sig.generics.is_empty() {
        out.push('<');
        for (i, gp) in sig.generics.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            out.push_str(&gp.name);
            if !gp.bounds.is_empty() {
                out.push_str(": ");
                let bounds: Vec<String> = gp.bounds.iter().map(|b| ctx.def_name(*b)).collect();
                out.push_str(&bounds.join(" & "));
            }
        }
        out.push('>');
    }

    out.push('(');
    for (i, p) in sig.params.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        out.push_str(&format_param_sig(ctx, p));
    }
    out.push(')');

    if !matches!(sig.kind, FuncKind::Init | FuncKind::SynthesizedInit)
        && !matches!(sig.ret_ty, Ty::Void)
    {
        out.push_str(" -> ");
        out.push_str(&ctx.display_ty(&sig.ret_ty));
    } else if matches!(sig.kind, FuncKind::Init | FuncKind::SynthesizedInit)
        && let Some(owner) = &sig.owner_ty
    {
        out.push_str(" -> ");
        out.push_str(&ctx.display_ty(owner));
    }

    out
}

/// Finds the checked declaration, including inferred parameter ownership.
fn checked_function(snap: &AnalysisSnapshot, def_id: DefId) -> Option<&HirFunction> {
    let module_id = snap.ctx.defs.get(&def_id)?.module_id;
    let module = snap.hir_modules.get(&module_id)?;
    iter_module_functions(module)
        .into_iter()
        .find(|f| f.def_id == def_id)
}

/// Keep inferred ownership out of the declared type. Show callers the
/// argument spelling and the source operation that makes a handoff necessary.
fn move_requirement(snap: &AnalysisSnapshot, param: &HirParam) -> Option<String> {
    if !param.is_sending {
        return None;
    }
    let name = &param.int_name;
    let label = param
        .ext_label
        .as_ref()
        .map(|s| format!("{s}: "))
        .unwrap_or_default();
    let mut hint = format!("When passing a local for `{name}`, write `{label}move {name}`.");
    if let Some(origin) = param.move_origin.filter(|s| !s.is_dummy())
        && let Some(file) = snap.source_map.get(origin.file)
    {
        let line = file.line_index(origin.start);
        let filename = file
            .name()
            .rsplit('/')
            .next()
            .unwrap_or(file.name())
            .replace('`', "");
        hint.push_str(&format!(
            " Ownership is required at `{filename}:{}`",
            line + 1
        ));
        if let Some(text) = file.line_text(line).map(str::trim)
            && !text.is_empty()
            && text.len() <= 140
            && !text.contains('`')
        {
            hint.push_str(&format!(" by `{text}`"));
        }
        hint.push('.');
    }
    Some(hint)
}

/// Formats a synthesized struct `copy(...)` signature for `st`.
pub fn format_struct_copy_sig(ctx: &SemaContext, st: &StructInfo, from_module: ModuleId) -> String {
    let same_module = st.module_id == from_module;
    let params: Vec<String> = st
        .fields
        .iter()
        .filter(|f| same_module || f.vis.is_pub())
        .map(|f| format!("{}: {} = ...", f.name, ctx.display_ty(&f.ty)))
        .collect();
    let vis_prefix = st
        .synthesized_ops
        .as_ref()
        .filter(|ops| ops.vis.is_pub())
        .map(|_| "pub ")
        .unwrap_or("");
    format!(
        "{vis_prefix}func copy({}) -> {}",
        params.join(", "),
        st.name
    )
}

/// Formats a synthesized struct memberwise `init(...)` signature for `st`.
pub fn format_struct_init_sig(ctx: &SemaContext, st: &StructInfo, from_module: ModuleId) -> String {
    let same_module = st.module_id == from_module;
    let params: Vec<String> = st
        .fields
        .iter()
        .filter(|f| same_module || f.vis.is_pub())
        .map(|f| {
            let def_suffix = if f.default_expr.is_some() || f.default_const.is_some() {
                " = ..."
            } else {
                ""
            };
            format!("{}: {}{def_suffix}", f.name, ctx.display_ty(&f.ty))
        })
        .collect();
    let vis_prefix = st
        .synthesized_ops
        .as_ref()
        .filter(|ops| ops.vis.is_pub())
        .map(|_| "pub ")
        .unwrap_or("");
    format!("{vis_prefix}init({}) -> {}", params.join(", "), st.name)
}

/// Formats derived `TypeFacts` (`Send`, `Drop`, cycle notes) as concise Markdown bullets.
pub fn format_type_facts(facts: &TypeFacts) -> Option<String> {
    let mut notes = Vec::new();
    if facts.is_send {
        if facts.send_conditional_params.is_empty() {
            notes.push("`Send`".to_string());
        } else {
            notes.push("conditional `Send`".to_string());
        }
    } else if let Some(reason) = &facts.non_send_reason {
        notes.push(format!("not `Send` ({reason})"));
    }
    if facts.has_drop {
        notes.push("implements `Drop`".to_string());
    }
    if facts.reaches_cycle {
        notes.push("may reach reference cycle".to_string());
    }
    if notes.is_empty() {
        None
    } else {
        Some(notes.join(" · "))
    }
}

/// Formats Markdown hover content with a `finch` fenced code block and optional doc / notes.
pub fn format_markdown_hover(signature: &str, doc: Option<&str>, extra: Option<&str>) -> String {
    let mut out = format!("```finch\n{signature}\n```");
    if let Some(extra_text) = extra
        && !extra_text.is_empty()
    {
        out.push_str("\n\n");
        out.push_str(extra_text);
    }
    if let Some(doc_text) = doc {
        let trimmed = doc_text.trim();
        if !trimmed.is_empty() {
            out.push_str("\n\n---\n\n");
            out.push_str(trimmed);
        }
    }
    out
}

/// Returns a brief built-in doc string for well-known prelude/stdlib declarations.
pub fn well_known_doc(wk: WellKnown) -> Option<&'static str> {
    match wk {
        WellKnown::Sequence => Some("A source that supplies a cursor with `iter()`."),
        WellKnown::SequenceIterMethod => Some(
            "Opens a new position on a collection. Calling `iter()` on a cursor returns the same position without advancing it.",
        ),
        WellKnown::Iterable => {
            Some("A source that can be traversed by `for` or opened inside `withCursor`.")
        }
        WellKnown::IterableCursorMethod => {
            Some("Opens a cursor whose workers belong to the supplied scope.")
        }
        WellKnown::IterableWithCursorMethod => {
            Some("Runs a closure with a cursor and drains any traversal workers before returning.")
        }
        WellKnown::Cursor => Some("A task-local position. Aliases advance the same cursor."),
        WellKnown::CursorNextMethod => {
            Some("Advances by one item and returns `nil` after exhaustion.")
        }
        WellKnown::Print => Some("Writes a formatted value followed by a newline to stdout."),
        WellKnown::Assert => Some("Checks a debug assertion condition; traps if false."),
        WellKnown::Precondition => {
            Some("Checks an invariant condition in all builds; traps if false.")
        }
        WellKnown::Scoped | WellKnown::ScopedAcquire => {
            Some("Runs a body with a guaranteed non-suspending, bounded `onExit:` cleanup action.")
        }
        WellKnown::WithScope => Some(
            "Creates a structured concurrency `Scope`; drains all child tasks before returning.",
        ),
        WellKnown::Send => {
            Some("Compiler-derived marker trait for values that can safely cross task boundaries.")
        }
        WellKnown::Drop => {
            Some("Deterministic finalizer run once on final strong release for acyclic classes.")
        }
        WellKnown::Scope => {
            Some("Structured concurrency scope owning spawned child tasks and services.")
        }
        WellKnown::Mutex => {
            Some("Data-owning mutual exclusion lock. Use `read`, `update`, or `withLock`.")
        }
        WellKnown::Service => {
            Some("Typed handle to an actor-like owner task started with `scope.serve(handle)`.")
        }
        WellKnown::Atomic => {
            Some("Lock-free atomic `Int` counter (`read()`, `add(_:)`, `fetchAdd(_:)`).")
        }
        WellKnown::Result => {
            Some("Fallible result `Result<T, E>` with `.ok(T)` and `.err(E)`. Propagate with `?`.")
        }
        WellKnown::Optional => Some("Optional value `T?` with `.some(T)` and `.none` (`nil`)."),
        WellKnown::Never => Some("Uninhabited empty enum used for impossible error types."),
        WellKnown::Field => Some("Decoded field presence `Field<T>`: `.missing` or `.present(T)`."),
        _ => None,
    }
}

/// Returns built-in property definitions `(name, type_display, doc)` for `ty`.
pub fn builtin_properties_for_ty(
    ctx: &SemaContext,
    ty: &Ty,
) -> Vec<(String, String, &'static str)> {
    match ty {
        Ty::String => vec![
            (
                "count".to_string(),
                "Int".to_string(),
                "Number of extended grapheme clusters in this string.",
            ),
            (
                "isEmpty".to_string(),
                "Bool".to_string(),
                "Returns `true` if the string has zero bytes.",
            ),
            (
                "utf8".to_string(),
                "Utf8View".to_string(),
                "UTF-8 byte view of the string.",
            ),
            (
                "utf16".to_string(),
                "Utf16View".to_string(),
                "UTF-16 code units. Supplementary scalars occupy two units.",
            ),
            (
                "utf32".to_string(),
                "Utf32View".to_string(),
                "UTF-32 code units, one per Unicode scalar.",
            ),
            (
                "scalars".to_string(),
                "ScalarView".to_string(),
                "Unicode scalar value view of the string.",
            ),
        ],
        Ty::Array(elem) => vec![
            (
                "count".to_string(),
                "Int".to_string(),
                "Number of elements in the array.",
            ),
            (
                "isEmpty".to_string(),
                "Bool".to_string(),
                "Returns `true` if the array is empty.",
            ),
            (
                "first".to_string(),
                format!("{}?", ctx.display_ty(elem)),
                "First element of the array, or `nil` if empty.",
            ),
            (
                "last".to_string(),
                format!("{}?", ctx.display_ty(elem)),
                "Last element of the array, or `nil` if empty.",
            ),
        ],
        Ty::Dict(_, _) | Ty::Set(_) => vec![
            (
                "count".to_string(),
                "Int".to_string(),
                "Number of entries in the collection.",
            ),
            (
                "isEmpty".to_string(),
                "Bool".to_string(),
                "Returns `true` if the collection is empty.",
            ),
        ],
        Ty::Optional(_) => vec![
            (
                "isSome".to_string(),
                "Bool".to_string(),
                "Returns `true` if the optional holds a value.",
            ),
            (
                "isNone".to_string(),
                "Bool".to_string(),
                "Returns `true` if the optional is `nil`.",
            ),
        ],
        Ty::Result { .. } => vec![
            (
                "isOk".to_string(),
                "Bool".to_string(),
                "Returns `true` if this result is `.ok`.",
            ),
            (
                "isErr".to_string(),
                "Bool".to_string(),
                "Returns `true` if this result is `.err`.",
            ),
        ],
        Ty::Float64 => vec![
            (
                "isNaN".to_string(),
                "Bool".to_string(),
                "Returns `true` if this `Float64` is IEEE-754 NaN.",
            ),
            (
                "isInfinite".to_string(),
                "Bool".to_string(),
                "Returns `true` if this `Float64` is positive or negative infinity.",
            ),
            (
                "isFinite".to_string(),
                "Bool".to_string(),
                "Returns `true` if this `Float64` is neither infinite nor NaN.",
            ),
            (
                "isSignNegative".to_string(),
                "Bool".to_string(),
                "Returns `true` if the IEEE-754 sign bit is set (including `-0.0`).",
            ),
        ],
        Ty::Opaque { def, .. } if WellKnown::is_string_view(*def) => {
            vec![
                (
                    "count".to_string(),
                    "Int".to_string(),
                    "Number of units in this view.",
                ),
                (
                    "isEmpty".to_string(),
                    "Bool".to_string(),
                    "Returns `true` if this view is empty.",
                ),
            ]
        }
        _ => Vec::new(),
    }
}

/// Methods available through generic bounds, including defaults, supertraits
/// and associated types. Completion and signature help use the same selectors.
pub fn bound_methods<'a>(
    snap: &'a AnalysisSnapshot,
    ty: &Ty,
    file: Option<FileId>,
    pos: BytePos,
) -> Vec<&'a FuncSig> {
    if ty.is_error() {
        return Vec::new();
    }
    let ctx = &snap.ctx;
    let env = file
        .and_then(|id| find_enclosing_function(snap, id, pos))
        .map(|f| finch_sema::assoc::WhereEnv::for_function(ctx, f))
        .unwrap_or_default();
    let mut bounds = env.bounds_of(ctx, ty);
    // Concrete containers also have compiler-supplied iteration methods.
    // A scoped stream can open a cursor but cannot use `iter()`.
    for required in [WellKnown::Sequence, WellKnown::Cursor, WellKnown::Iterable] {
        let id = required.def_id();
        if !bounds.contains(&id) && finch_sema::traits::satisfies_trait(ctx, ty, id, &env) {
            bounds.push(id);
        }
    }
    bounds.sort_unstable();
    bounds
        .into_iter()
        .filter_map(|bound| ctx.traits.get(&bound))
        .flat_map(|info| &info.methods)
        .filter_map(|id| ctx.funcs.get(id))
        .filter(|sig| !sig.is_static && sig.def_id != WellKnown::DropMethod.def_id())
        .collect()
}

/// A ranges extension is a public function called with an implicit source.
/// Keep the real DefId and source span for docs and navigation, while hiding
/// that source in the editor's call signature.
pub fn range_methods(
    snap: &AnalysisSnapshot,
    module: ModuleId,
    ty: &Ty,
    file: Option<FileId>,
    pos: BytePos,
    in_test: bool,
) -> Vec<FuncSig> {
    if ty.is_error() {
        return Vec::new();
    }
    let env = file
        .and_then(|id| find_enclosing_function(snap, id, pos))
        .map(|f| finch_sema::assoc::WhereEnv::for_function(&snap.ctx, f))
        .unwrap_or_default();
    finch_sema::ranges::extensions(&snap.ctx, &env, module, ty, in_test)
        .filter_map(|(name, id)| {
            let mut sig = snap.ctx.funcs.get(&id)?.clone();
            let (source, rest) = sig.params.split_first()?;
            let mut bindings = std::collections::HashMap::new();
            let mut bind = |formal: &Ty, actual: &Ty| {
                if let Ty::Param { id, .. } = formal {
                    bindings.insert(*id, actual.clone());
                }
            };
            match (&source.ty, ty) {
                (Ty::Array(a), Ty::Array(b)) => bind(a, b),
                (Ty::Opaque { args: a, .. }, Ty::Opaque { args: b, .. }) => {
                    for (a, b) in a.iter().zip(b) {
                        bind(a, b);
                    }
                }
                (formal, actual) => bind(formal, actual),
            }
            let specialize = |ty: &Ty| env.normalize(&snap.ctx, &ty.substitute(&bindings, None));
            sig.name = name.into();
            sig.params = rest.to_vec();
            sig.generics.retain(|p| !bindings.contains_key(&p.id));
            for param in &mut sig.params {
                param.ty = specialize(&param.ty);
            }
            sig.ret_ty = specialize(&sig.ret_ty);
            sig.callable_key = finch_sema::CallableKey::new(
                name,
                sig.params.iter().map(|p| p.ext_label.clone()).collect(),
            );
            Some(sig)
        })
        .collect()
}

/// Maps a semantic [`Ty`] to its key in `SemaContext::builtin_methods`, if any.
pub fn builtin_method_key(ty: &Ty) -> Option<&'static str> {
    match ty {
        Ty::String => Some("String"),
        Ty::Array(_) => Some("Array"),
        Ty::Dict(_, _) => Some("Dict"),
        Ty::Set(_) => Some("Set"),
        Ty::Int(_) => Some("Int"),
        Ty::Float64 => Some("Float64"),
        Ty::Result { .. } => Some("Result"),
        Ty::Optional(_) => Some("Optional"),
        _ => None,
    }
}

/// Iterates over every [`HirFunction`] (free functions + `impl` methods + trait default methods)
/// inside `hir_mod`.
pub fn iter_module_functions(hir_mod: &HirModule) -> Vec<&HirFunction> {
    let mut out = Vec::new();
    for f in &hir_mod.functions {
        out.push(f);
    }
    for imp in &hir_mod.impls {
        for m in &imp.methods {
            out.push(m);
        }
    }
    for tr in &hir_mod.traits {
        for m in &tr.methods {
            out.push(m);
        }
    }
    out
}

/// Finds the [`HirFunction`] enclosing `(file_id, offset)` in `snap`.
pub fn find_enclosing_function(
    snap: &AnalysisSnapshot,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirFunction> {
    let mut best: Option<&HirFunction> = None;
    for hir_mod in snap.hir_modules.values() {
        for f in iter_module_functions(hir_mod) {
            if f.span.file == file_id && span_contains_inclusive(f.span, offset) {
                match best {
                    None => best = Some(f),
                    Some(prev) if f.span.len() < prev.span.len() => best = Some(f),
                    _ => {}
                }
            }
        }
    }
    best
}

/// Probe the position just after a receiver. Expression lookups include
/// their end position, so probing the closing parenthesis of `f(x).` would
/// select `x` when its span ends at that parenthesis.
fn receiver_end(text: &str, dot_offset: usize) -> BytePos {
    let end = text
        .get(..dot_offset)
        .map_or(dot_offset, |s| s.trim_end().len());
    BytePos::new(end as u32)
}

/// Finds the narrowest [`HirExpr`] containing `offset` inside `block`, along with
/// all locals active in scope at `offset` (including enclosing closure params/locals).
pub fn find_innermost_expr(
    func: &HirFunction,
    file_id: FileId,
    offset: BytePos,
) -> Option<(&HirExpr, Vec<&HirLocal>)> {
    let body = func.body.as_ref()?;
    let mut scope_locals: Vec<&HirLocal> = func.locals.iter().collect();
    let mut best: Option<(&HirExpr, Vec<&HirLocal>)> = None;
    visit_block_for_expr(body, file_id, offset, &mut scope_locals, &mut best);
    best
}

fn visit_block_for_expr<'a>(
    block: &'a HirBlock,
    file_id: FileId,
    offset: BytePos,
    scope_locals: &mut Vec<&'a HirLocal>,
    best: &mut Option<(&'a HirExpr, Vec<&'a HirLocal>)>,
) {
    for stmt in &block.stmts {
        visit_stmt_for_expr(stmt, file_id, offset, scope_locals, best);
    }
    if let Some(tail) = &block.tail_expr {
        visit_expr_for_pos(tail, file_id, offset, scope_locals, best);
    }
}

fn visit_stmt_for_expr<'a>(
    stmt: &'a HirStmt,
    file_id: FileId,
    offset: BytePos,
    scope_locals: &mut Vec<&'a HirLocal>,
    best: &mut Option<(&'a HirExpr, Vec<&'a HirLocal>)>,
) {
    match &stmt.kind {
        HirStmtKind::Let { init, .. } | HirStmtKind::Var { init, .. } => {
            if let Some(e) = init {
                visit_expr_for_pos(e, file_id, offset, scope_locals, best);
            }
        }
        HirStmtKind::ParLet { init, .. } => {
            visit_expr_for_pos(init, file_id, offset, scope_locals, best);
        }
        HirStmtKind::Assign { target, value, .. } => {
            visit_assign_target_for_expr(target, file_id, offset, scope_locals, best);
            visit_expr_for_pos(value, file_id, offset, scope_locals, best);
        }
        HirStmtKind::Return(Some(e)) | HirStmtKind::Expr(e) => {
            visit_expr_for_pos(e, file_id, offset, scope_locals, best);
        }
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                visit_cond_for_expr(c, file_id, offset, scope_locals, best);
            }
            visit_block_for_expr(else_body, file_id, offset, scope_locals, best);
        }
        HirStmtKind::While { conditions, body } => {
            for c in conditions {
                visit_cond_for_expr(c, file_id, offset, scope_locals, best);
            }
            visit_block_for_expr(body, file_id, offset, scope_locals, best);
        }
        HirStmtKind::For { iterable, body, .. } => {
            visit_expr_for_pos(iterable, file_id, offset, scope_locals, best);
            visit_block_for_expr(body, file_id, offset, scope_locals, best);
        }
        HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
    }
}

fn visit_assign_target_for_expr<'a>(
    target: &'a finch_sema::hir::HirAssignTarget,
    file_id: FileId,
    offset: BytePos,
    scope_locals: &mut Vec<&'a HirLocal>,
    best: &mut Option<(&'a HirExpr, Vec<&'a HirLocal>)>,
) {
    match target {
        finch_sema::hir::HirAssignTarget::Field { receiver, .. } => {
            visit_expr_for_pos(receiver, file_id, offset, scope_locals, best);
        }
        finch_sema::hir::HirAssignTarget::Index {
            receiver, index, ..
        } => {
            visit_expr_for_pos(receiver, file_id, offset, scope_locals, best);
            visit_expr_for_pos(index, file_id, offset, scope_locals, best);
        }
        finch_sema::hir::HirAssignTarget::Tuple(elems) => {
            for e in elems {
                visit_assign_target_for_expr(e, file_id, offset, scope_locals, best);
            }
        }
        finch_sema::hir::HirAssignTarget::Local(_) | finch_sema::hir::HirAssignTarget::Wildcard => {
        }
    }
}

fn visit_cond_for_expr<'a>(
    cond: &'a HirCondition,
    file_id: FileId,
    offset: BytePos,
    scope_locals: &mut Vec<&'a HirLocal>,
    best: &mut Option<(&'a HirExpr, Vec<&'a HirLocal>)>,
) {
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => {
            visit_expr_for_pos(e, file_id, offset, scope_locals, best);
        }
    }
}

fn visit_expr_for_pos<'a>(
    expr: &'a HirExpr,
    file_id: FileId,
    offset: BytePos,
    scope_locals: &mut Vec<&'a HirLocal>,
    best: &mut Option<(&'a HirExpr, Vec<&'a HirLocal>)>,
) {
    let on_move = matches!(expr.kind, HirExprKind::Move { marker, .. }
        if marker.file == file_id && span_contains_inclusive(marker, offset));
    if on_move || (expr.span.file == file_id && span_contains_inclusive(expr.span, offset)) {
        let replace = match best {
            None => true,
            // A generated default or variadic pack borrows the function
            // call's span. Keep the selector, still visiting actual arguments.
            // Enum cases such as the implicit .some in a?.b are transparent.
            Some((prev, _)) if expr.span == prev.span => !matches!(
                prev.kind,
                HirExprKind::Call {
                    target: CallTarget::Direct { .. }
                        | CallTarget::TraitConformance { .. }
                        | CallTarget::GenericTrait { .. }
                        | CallTarget::ExistentialWitness { .. },
                    ..
                }
            ),
            Some((prev, _)) => expr.span.len() <= prev.span.len(),
        };
        if replace {
            *best = Some((expr, scope_locals.clone()));
        }
    }

    match &expr.kind {
        HirExprKind::InterpolatedString(parts) => {
            for part in parts {
                for e in part.expressions() {
                    visit_expr_for_pos(e, file_id, offset, scope_locals, best);
                }
            }
        }
        HirExprKind::FuncRef {
            receiver: Some(rec),
            ..
        }
        | HirExprKind::Unary { operand: rec, .. }
        | HirExprKind::FieldAccess { receiver: rec, .. }
        | HirExprKind::ComputedPropAccess { receiver: rec, .. }
        | HirExprKind::TupleIndex { receiver: rec, .. }
        | HirExprKind::Propagate(rec)
        | HirExprKind::ForceUnwrap(rec)
        | HirExprKind::BoxExistential { inner: rec, .. }
        | HirExprKind::Expect { expr: rec, .. } => {
            visit_expr_for_pos(rec, file_id, offset, scope_locals, best);
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            visit_expr_for_pos(lhs, file_id, offset, scope_locals, best);
            visit_expr_for_pos(rhs, file_id, offset, scope_locals, best);
        }
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
            for e in elems {
                visit_expr_for_pos(e, file_id, offset, scope_locals, best);
            }
        }
        HirExprKind::DictLit(entries) => {
            for (k, v) in entries {
                visit_expr_for_pos(k, file_id, offset, scope_locals, best);
                visit_expr_for_pos(v, file_id, offset, scope_locals, best);
            }
        }
        HirExprKind::Index {
            receiver, index, ..
        } => {
            visit_expr_for_pos(receiver, file_id, offset, scope_locals, best);
            visit_expr_for_pos(index, file_id, offset, scope_locals, best);
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            if let Some(c) = callee {
                visit_expr_for_pos(c, file_id, offset, scope_locals, best);
            }
            if let Some(r) = receiver {
                visit_expr_for_pos(r, file_id, offset, scope_locals, best);
            }
            for a in args {
                visit_expr_for_pos(a, file_id, offset, scope_locals, best);
            }
        }
        HirExprKind::Closure { locals, body, .. } => {
            let prev_len = scope_locals.len();
            scope_locals.extend(locals.iter());
            visit_block_for_expr(body, file_id, offset, scope_locals, best);
            scope_locals.truncate(prev_len);
        }
        HirExprKind::Block(b) => {
            visit_block_for_expr(b, file_id, offset, scope_locals, best);
        }
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                visit_cond_for_expr(c, file_id, offset, scope_locals, best);
            }
            visit_block_for_expr(then_branch, file_id, offset, scope_locals, best);
            if let Some(eb) = else_branch {
                visit_expr_for_pos(eb, file_id, offset, scope_locals, best);
            }
        }
        HirExprKind::Match { subject, arms } => {
            visit_expr_for_pos(subject, file_id, offset, scope_locals, best);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    visit_expr_for_pos(g, file_id, offset, scope_locals, best);
                }
                visit_expr_for_pos(&arm.body, file_id, offset, scope_locals, best);
            }
        }
        HirExprKind::IntLit { .. }
        | HirExprKind::FloatLit(_)
        | HirExprKind::BoolLit(_)
        | HirExprKind::NilLit
        | HirExprKind::StringLit(_)
        | HirExprKind::Local(_)
        | HirExprKind::Move { .. }
        | HirExprKind::ModuleLet(_)
        | HirExprKind::FuncRef { receiver: None, .. }
        | HirExprKind::EnumUnit { .. }
        | HirExprKind::Error => {}
    }
}

/// Checks `span.start <= pos && pos <= span.end` for a non-dummy span.
pub const fn span_contains_inclusive(span: Span, pos: BytePos) -> bool {
    !span.is_dummy() && span.start.0 <= pos.0 && pos.0 <= span.end.0
}

/// Finds a local in `locals` matching `id`.
pub fn find_local<'a>(locals: &[&'a HirLocal], id: LocalId) -> Option<&'a HirLocal> {
    locals.iter().copied().find(|l| l.id == id)
}

/// Finds a local declared at or enclosing `offset` in `func` (including inside closures).
pub fn find_local_at_span(
    func: &HirFunction,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirLocal> {
    for l in &func.locals {
        if l.span.file == file_id && span_contains_inclusive(l.span, offset) {
            return Some(l);
        }
    }
    if let Some(body) = &func.body
        && let Some(l) = find_closure_local_in_block(body, file_id, offset)
    {
        return Some(l);
    }
    None
}

fn find_closure_local_in_block(
    block: &HirBlock,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirLocal> {
    for stmt in &block.stmts {
        if let Some(l) = find_closure_local_in_stmt(stmt, file_id, offset) {
            return Some(l);
        }
    }
    if let Some(tail) = &block.tail_expr
        && let Some(l) = find_closure_local_in_expr(tail, file_id, offset)
    {
        return Some(l);
    }
    None
}

fn find_closure_local_in_stmt(
    stmt: &HirStmt,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirLocal> {
    match &stmt.kind {
        HirStmtKind::Let { init: Some(e), .. }
        | HirStmtKind::Var { init: Some(e), .. }
        | HirStmtKind::ParLet { init: e, .. }
        | HirStmtKind::Return(Some(e))
        | HirStmtKind::Expr(e) => find_closure_local_in_expr(e, file_id, offset),
        HirStmtKind::Assign { value, .. } => find_closure_local_in_expr(value, file_id, offset),
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                if let Some(l) = find_closure_local_in_cond(c, file_id, offset) {
                    return Some(l);
                }
            }
            find_closure_local_in_block(else_body, file_id, offset)
        }
        HirStmtKind::While { conditions, body } => {
            for c in conditions {
                if let Some(l) = find_closure_local_in_cond(c, file_id, offset) {
                    return Some(l);
                }
            }
            find_closure_local_in_block(body, file_id, offset)
        }
        HirStmtKind::For { iterable, body, .. } => {
            find_closure_local_in_expr(iterable, file_id, offset)
                .or_else(|| find_closure_local_in_block(body, file_id, offset))
        }
        _ => None,
    }
}

fn find_closure_local_in_cond(
    cond: &HirCondition,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirLocal> {
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => find_closure_local_in_expr(e, file_id, offset),
    }
}

fn find_closure_local_in_expr(
    expr: &HirExpr,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirLocal> {
    match &expr.kind {
        HirExprKind::Closure { locals, body, .. } => {
            for l in locals {
                if l.span.file == file_id && span_contains_inclusive(l.span, offset) {
                    return Some(l);
                }
            }
            find_closure_local_in_block(body, file_id, offset)
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            if let Some(c) = callee
                && let Some(l) = find_closure_local_in_expr(c, file_id, offset)
            {
                return Some(l);
            }
            if let Some(r) = receiver
                && let Some(l) = find_closure_local_in_expr(r, file_id, offset)
            {
                return Some(l);
            }
            for a in args {
                if let Some(l) = find_closure_local_in_expr(a, file_id, offset) {
                    return Some(l);
                }
            }
            None
        }
        HirExprKind::Block(b) => find_closure_local_in_block(b, file_id, offset),
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                if let Some(l) = find_closure_local_in_cond(c, file_id, offset) {
                    return Some(l);
                }
            }
            find_closure_local_in_block(then_branch, file_id, offset).or_else(|| {
                else_branch
                    .as_deref()
                    .and_then(|e| find_closure_local_in_expr(e, file_id, offset))
            })
        }
        HirExprKind::Match { subject, arms } => {
            find_closure_local_in_expr(subject, file_id, offset).or_else(|| {
                arms.iter().find_map(|arm| {
                    arm.guard
                        .as_ref()
                        .and_then(|g| find_closure_local_in_expr(g, file_id, offset))
                        .or_else(|| find_closure_local_in_expr(&arm.body, file_id, offset))
                })
            })
        }
        HirExprKind::Binary { lhs, rhs, .. } => find_closure_local_in_expr(lhs, file_id, offset)
            .or_else(|| find_closure_local_in_expr(rhs, file_id, offset)),
        HirExprKind::Unary { operand, .. }
        | HirExprKind::FieldAccess {
            receiver: operand, ..
        }
        | HirExprKind::ComputedPropAccess {
            receiver: operand, ..
        }
        | HirExprKind::TupleIndex {
            receiver: operand, ..
        }
        | HirExprKind::Propagate(operand)
        | HirExprKind::ForceUnwrap(operand)
        | HirExprKind::BoxExistential { inner: operand, .. }
        | HirExprKind::Expect { expr: operand, .. } => {
            find_closure_local_in_expr(operand, file_id, offset)
        }
        HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => elems
            .iter()
            .find_map(|e| find_closure_local_in_expr(e, file_id, offset)),
        HirExprKind::DictLit(entries) => entries.iter().find_map(|(k, v)| {
            find_closure_local_in_expr(k, file_id, offset)
                .or_else(|| find_closure_local_in_expr(v, file_id, offset))
        }),
        _ => None,
    }
}

/// Resolves a pattern at `offset` inside `func` (e.g. an enum case pattern or binding).
pub fn find_pattern_at_offset(
    func: &HirFunction,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirPattern> {
    let body = func.body.as_ref()?;
    find_pattern_in_block(body, file_id, offset)
}

fn find_pattern_in_block(
    block: &HirBlock,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirPattern> {
    for stmt in &block.stmts {
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                if let Some(p) = find_innermost_pattern(pattern, file_id, offset) {
                    return Some(p);
                }
                if let Some(e) = init
                    && let Some(p) = find_pattern_in_expr(e, file_id, offset)
                {
                    return Some(p);
                }
            }
            HirStmtKind::For {
                pattern,
                iterable,
                body,
                ..
            } => {
                if let Some(p) = find_innermost_pattern(pattern, file_id, offset) {
                    return Some(p);
                }
                if let Some(p) = find_pattern_in_expr(iterable, file_id, offset)
                    .or_else(|| find_pattern_in_block(body, file_id, offset))
                {
                    return Some(p);
                }
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    if let HirCondition::Case { pattern, value } = c
                        && let Some(p) = find_innermost_pattern(pattern, file_id, offset)
                            .or_else(|| find_pattern_in_expr(value, file_id, offset))
                    {
                        return Some(p);
                    }
                }
                if let Some(p) = find_pattern_in_block(else_body, file_id, offset) {
                    return Some(p);
                }
            }
            HirStmtKind::While { conditions, body } => {
                for c in conditions {
                    if let HirCondition::Case { pattern, value } = c
                        && let Some(p) = find_innermost_pattern(pattern, file_id, offset)
                            .or_else(|| find_pattern_in_expr(value, file_id, offset))
                    {
                        return Some(p);
                    }
                }
                if let Some(p) = find_pattern_in_block(body, file_id, offset) {
                    return Some(p);
                }
            }
            HirStmtKind::Expr(e)
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::ParLet { init: e, .. } => {
                if let Some(p) = find_pattern_in_expr(e, file_id, offset) {
                    return Some(p);
                }
            }
            _ => {}
        }
    }
    if let Some(tail) = &block.tail_expr {
        return find_pattern_in_expr(tail, file_id, offset);
    }
    None
}

fn find_pattern_in_expr(expr: &HirExpr, file_id: FileId, offset: BytePos) -> Option<&HirPattern> {
    match &expr.kind {
        HirExprKind::Match { subject, arms } => {
            if let Some(p) = find_pattern_in_expr(subject, file_id, offset) {
                return Some(p);
            }
            for arm in arms {
                if let Some(p) = find_innermost_pattern(&arm.pattern, file_id, offset) {
                    return Some(p);
                }
                if let Some(p) = find_pattern_in_expr(&arm.body, file_id, offset) {
                    return Some(p);
                }
            }
            None
        }
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                if let HirCondition::Case { pattern, value } = c
                    && let Some(p) = find_innermost_pattern(pattern, file_id, offset)
                        .or_else(|| find_pattern_in_expr(value, file_id, offset))
                {
                    return Some(p);
                }
            }
            find_pattern_in_block(then_branch, file_id, offset).or_else(|| {
                else_branch
                    .as_deref()
                    .and_then(|e| find_pattern_in_expr(e, file_id, offset))
            })
        }
        HirExprKind::Block(b) | HirExprKind::Closure { body: b, .. } => {
            find_pattern_in_block(b, file_id, offset)
        }
        HirExprKind::Call { args, receiver, .. } => receiver
            .as_deref()
            .and_then(|r| find_pattern_in_expr(r, file_id, offset))
            .or_else(|| {
                args.iter()
                    .find_map(|a| find_pattern_in_expr(a, file_id, offset))
            }),
        _ => None,
    }
}

fn find_innermost_pattern(
    pat: &HirPattern,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirPattern> {
    if pat.span.file != file_id || !span_contains_inclusive(pat.span, offset) {
        return None;
    }
    match &pat.kind {
        HirPatternKind::Tuple(sub)
        | HirPatternKind::Or(sub)
        | HirPatternKind::EnumCase { args: sub, .. } => {
            for s in sub {
                if let Some(inner) = find_innermost_pattern(s, file_id, offset) {
                    return Some(inner);
                }
            }
            Some(pat)
        }
        _ => Some(pat),
    }
}

/// Test-only names are available in the test's body, including when an
/// incomplete expression left the current HIR without a resolved call.
pub fn in_test_body(snap: &AnalysisSnapshot, file: FileId, offset: BytePos) -> bool {
    snap.ast_files.get(&file).is_some_and(|ast| {
        ast.decls.iter().any(|decl| {
            matches!(&decl.kind,
            ast::DeclKind::Func(func) if func.is_test && func.body.as_ref()
                .is_some_and(|body| span_contains_inclusive(body.span, offset)))
        })
    })
}

/// Resolves a nominal type/trait/alias name visible from `module_id` in `ctx`.
pub fn resolve_visible_type(
    ctx: &SemaContext,
    module_id: ModuleId,
    name: &str,
    in_test: bool,
) -> Option<DefId> {
    if let Some(scope) = ctx.modules.get(&module_id) {
        if let Some(&def_id) = scope.types.get(name) {
            return Some(def_id);
        }
        for &imp in scope
            .imports
            .iter()
            .chain(scope.test_imports.iter().filter(|_| in_test))
        {
            if let Some(imp_scope) = ctx.modules.get(&imp)
                && let Some(&def_id) = imp_scope.types.get(name)
            {
                let is_pub = ctx.defs.get(&def_id).is_some_and(|d| d.vis.is_pub());
                if is_pub {
                    return Some(def_id);
                }
            }
        }
    }
    if let Some(prelude) = ctx.modules.get(&ModuleId::PRELUDE)
        && let Some(&def_id) = prelude.types.get(name)
    {
        return Some(def_id);
    }
    None
}

/// Resolves a `module.Item` qualified type or value reference from `module_id`.
pub fn resolve_qualified_def(
    ctx: &SemaContext,
    module_id: ModuleId,
    qualifier: &str,
    member: &str,
    in_test: bool,
) -> Option<DefId> {
    let target_mod = resolve_module_qualifier(ctx, module_id, qualifier, in_test)?;
    let target_scope = ctx.modules.get(&target_mod)?;
    if let Some(&def_id) = target_scope.types.get(member) {
        return Some(def_id);
    }
    if let Some(&def_id) = target_scope.values.get(member) {
        return Some(def_id);
    }
    if let Some(ids) = target_scope.funcs_by_base.get(member) {
        return ids.first().copied();
    }
    None
}

/// Resolves an imported module qualifier (like `"math"` or `"io"`) from `module_id`.
pub fn resolve_module_qualifier(
    ctx: &SemaContext,
    module_id: ModuleId,
    qualifier: &str,
    in_test: bool,
) -> Option<ModuleId> {
    let scope = ctx.modules.get(&module_id)?;
    scope
        .imported_names
        .get(qualifier)
        .or_else(|| scope.test_imported_names.get(qualifier).filter(|_| in_test))
        .copied()
}

/// Ensures `selection` is strictly inside `outer`, clamping safely to maintain the
/// LSP `DocumentSymbol` invariant (`outer.start <= selection.start <= selection.end <= outer.end`).
pub fn clamp_selection_range(outer: Range, selection: Range) -> Range {
    let start = if selection.start < outer.start {
        outer.start
    } else if selection.start > outer.end {
        outer.end
    } else {
        selection.start
    };
    let end = if selection.end < start {
        start
    } else if selection.end > outer.end {
        outer.end
    } else {
        selection.end
    };
    Range::new(start, end)
}

/// Extracts the canonical target [`DefId`] from a [`CallTarget`], when one exists.
pub fn call_target_def(target: &CallTarget) -> Option<DefId> {
    match target {
        CallTarget::Direct { def_id, .. } => Some(*def_id),
        CallTarget::TraitConformance { method_def, .. }
        | CallTarget::GenericTrait { method_def, .. }
        | CallTarget::ExistentialWitness { method_def, .. } => Some(*method_def),
        CallTarget::StructInit { struct_def, .. } | CallTarget::StructCopy { struct_def, .. } => {
            Some(*struct_def)
        }
        CallTarget::ClassInit { class_def, .. } => Some(*class_def),
        CallTarget::EnumVariant { enum_def, .. } => Some(*enum_def),
        CallTarget::NumericConversion(_)
        | CallTarget::Indirect
        | CallTarget::ExternalFfi { .. }
        | CallTarget::Error => None,
    }
}

/// Resolves the [`DefId`] for any [`CallTarget`], including [`CallTarget::ExternalFfi`]
/// calls resolved via their unique `ffi_c_symbol` in `ctx.funcs`.
pub fn resolve_call_target_def(ctx: &SemaContext, target: &CallTarget) -> Option<DefId> {
    if let Some(def_id) = call_target_def(target) {
        return Some(def_id);
    }
    if let CallTarget::ExternalFfi {
        module_id,
        c_symbol,
        ..
    } = target
    {
        return ctx
            .funcs
            .iter()
            .find(|(_, sig)| {
                sig.module_id == *module_id
                    && sig.ffi_c_symbol.as_deref() == Some(c_symbol.as_str())
            })
            .map(|(&def_id, _)| def_id);
    }
    None
}

/// Finds the AST `name.span` corresponding to a declaration span in `ast_files`.
pub fn ast_name_span_for_decl(snap: &AnalysisSnapshot, decl_span: Span) -> Option<Span> {
    let sf = snap.ast_files.get(&decl_span.file)?;
    for decl in &sf.decls {
        match &decl.kind {
            ast::DeclKind::Func(f) if f.span == decl_span || decl.span == decl_span => {
                return Some(f.name.span);
            }
            ast::DeclKind::Struct(s) => {
                if s.span == decl_span || decl.span == decl_span {
                    return Some(s.name.span);
                }
                for field in &s.fields {
                    if field.span == decl_span {
                        return Some(field.name.span);
                    }
                }
                for prop in &s.computed_props {
                    if prop.span == decl_span {
                        return Some(prop.name.span);
                    }
                }
            }
            ast::DeclKind::Class(c) => {
                if c.span == decl_span || decl.span == decl_span {
                    return Some(c.name.span);
                }
                for field in &c.fields {
                    if field.span == decl_span {
                        return Some(field.name.span);
                    }
                }
                for prop in &c.computed_props {
                    if prop.span == decl_span {
                        return Some(prop.name.span);
                    }
                }
            }
            ast::DeclKind::Enum(e) => {
                if e.span == decl_span || decl.span == decl_span {
                    return Some(e.name.span);
                }
                for case in &e.cases {
                    if case.span == decl_span {
                        return Some(case.name.span);
                    }
                }
            }
            ast::DeclKind::Trait(t) => {
                if t.span == decl_span || decl.span == decl_span {
                    return Some(t.name.span);
                }
                for assoc in &t.assoc_types {
                    if assoc.span == decl_span {
                        return Some(assoc.name.span);
                    }
                }
                for m in &t.methods {
                    if m.span == decl_span {
                        return Some(m.name.span);
                    }
                }
            }
            ast::DeclKind::Impl(imp) => {
                for item in &imp.items {
                    match item {
                        ast::ImplItem::Method(m) if m.span == decl_span => {
                            return Some(m.name.span);
                        }
                        ast::ImplItem::Init(init) if init.span == decl_span => {
                            return Some(init.span);
                        }
                        _ => {}
                    }
                }
            }
            ast::DeclKind::TypeAlias(ta) if ta.span == decl_span || decl.span == decl_span => {
                return Some(ta.name.span);
            }
            ast::DeclKind::ModuleLet(ml) if ml.span == decl_span || decl.span == decl_span => {
                return Some(ml.name.span);
            }
            _ => {}
        }
    }
    None
}

/// Helper to check whether a declaration is publicly visible or defined in `from_module`.
pub fn is_visible_from(vis: Vis, def_module: ModuleId, from_module: ModuleId) -> bool {
    vis.is_pub() || def_module == from_module
}

/// Render the same caller labels in hovers, completions and parameter hints.
fn case_parameters(ctx: &SemaContext, case: &finch_sema::hir::HirEnumCase) -> Vec<String> {
    case.payload
        .iter()
        .enumerate()
        .map(|(i, ty)| {
            let ty = ctx.display_ty(ty);
            match case.labels.get(i).and_then(Option::as_deref) {
                Some(name) => format!("{name}: {ty}"),
                None => ty,
            }
        })
        .collect()
}
