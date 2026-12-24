//! Semantic & syntactic analysis modules powering LSP features.

pub mod actions;
pub mod completion;
pub mod diagnostics;
pub mod goto;
pub mod hover;
pub mod inlay;
mod references;
pub mod signature;
pub mod symbols;

use finch_diagnostics::{BytePos, FileId, SourceFile, Span};
use finch_sema::collect::{FuncSig, SemaContext, StructInfo};
pub use finch_sema::presentation::{builtin_properties_for_ty, format_func_sig, format_param_sig};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, HirExpr, HirExprKind, HirFunction, HirLocal, HirParam, HirPattern,
    HirPatternKind, LocalId, ModuleId, Ty, TypeFacts, Vis, WellKnown,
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

/// Finds the checked declaration, including inferred parameter ownership.
fn checked_function(snap: &AnalysisSnapshot, def_id: DefId) -> Option<&HirFunction> {
    let module_id = snap.ctx.defs.get(&def_id)?.module_id;
    let module = snap.hir_modules.get(&module_id)?;
    module.callables().find(|f| f.def_id == def_id)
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

/// Finds the [`HirFunction`] enclosing `(file_id, offset)` in `snap`.
pub fn find_enclosing_function(
    snap: &AnalysisSnapshot,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirFunction> {
    let mut best: Option<&HirFunction> = None;
    for hir_mod in snap.hir_modules.values() {
        for f in hir_mod.callables() {
            if span_covers(f.span, file_id, offset) {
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
    let mut search = InnermostExpr {
        file: file_id,
        offset,
        locals: func.locals.iter().collect(),
        best: None,
    };
    visit::visit_block(func.body.as_ref()?, &mut search);
    search.best
}

struct InnermostExpr<'a> {
    file: FileId,
    offset: BytePos,
    locals: Vec<&'a HirLocal>,
    best: Option<(&'a HirExpr, Vec<&'a HirLocal>)>,
}

impl<'a> Visitor<'a> for InnermostExpr<'a> {
    fn expression(&mut self, expr: &'a HirExpr) -> bool {
        let here = |span| span_covers(span, self.file, self.offset);
        if here(expr.span) || matches!(expr.kind, HirExprKind::Move { marker, .. } if here(marker))
        {
            let replace = match &self.best {
                None => true,
                // A generated default or variadic pack borrows the function
                // call's span. Keep the selector, still visiting actual arguments.
                // The implicit .some in a?.b is transparent.
                Some((prev, _)) if expr.span == prev.span => {
                    !matches!(
                        &prev.kind,
                        HirExprKind::Call {
                            target: CallTarget::Direct { .. }
                                | CallTarget::TraitConformance { .. }
                                | CallTarget::GenericTrait { .. }
                                | CallTarget::ExistentialWitness { .. },
                            ..
                        }
                    ) && !matches!(
                        &prev.kind,
                        HirExprKind::Call {
                            target: CallTarget::EnumVariant { enum_def, .. },
                            ..
                        } if *enum_def != WellKnown::Optional.def_id()
                    )
                }
                Some((prev, _)) => expr.span.len() <= prev.span.len(),
            };
            if replace {
                self.best = Some((expr, self.locals.clone()));
            }
        }
        if let HirExprKind::Closure { locals, .. } = &expr.kind {
            let enclosing = self.locals.len();
            self.locals.extend(locals);
            visit::walk_expr(expr, self);
            self.locals.truncate(enclosing);
            return false;
        }
        true
    }
}

/// Checks `span.start <= pos && pos <= span.end` for a non-dummy span.
pub const fn span_contains_inclusive(span: Span, pos: BytePos) -> bool {
    !span.is_dummy() && span.start.0 <= pos.0 && pos.0 <= span.end.0
}

/// Whether a span of `file` contains `pos`.
pub fn span_covers(span: Span, file: FileId, pos: BytePos) -> bool {
    span.file == file && span_contains_inclusive(span, pos)
}

/// Finds a local in `locals` matching `id`.
pub fn find_local<'a>(locals: &[&'a HirLocal], id: LocalId) -> Option<&'a HirLocal> {
    locals.iter().copied().find(|l| l.id == id)
}

/// Finds a local of `func` or of a closure inside it.
pub fn find_declared_local<'a>(
    func: &'a HirFunction,
    mut wanted: impl FnMut(&HirLocal) -> bool,
) -> Option<&'a HirLocal> {
    let mut found = func.locals.iter().find(|local| wanted(local));
    if found.is_none()
        && let Some(body) = &func.body
    {
        visit::visit_block(body, &mut |expr: &'a HirExpr| {
            if found.is_none()
                && let HirExprKind::Closure { locals, .. } = &expr.kind
            {
                found = locals.iter().find(|local| wanted(local));
            }
            found.is_none()
        });
    }
    found
}

/// Resolves a pattern at `offset` inside `func` (e.g. an enum case pattern or binding).
pub fn find_pattern_at_offset(
    func: &HirFunction,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirPattern> {
    struct PatternAt<'a> {
        file: FileId,
        offset: BytePos,
        found: Option<&'a HirPattern>,
    }

    impl<'a> Visitor<'a> for PatternAt<'a> {
        fn pattern(&mut self, pattern: &'a HirPattern) {
            if self.found.is_none() {
                self.found = find_innermost_pattern(pattern, self.file, self.offset);
            }
        }
    }

    let mut search = PatternAt {
        file: file_id,
        offset,
        found: None,
    };
    visit::visit_block(func.body.as_ref()?, &mut search);
    search.found
}

fn find_innermost_pattern(
    pat: &HirPattern,
    file_id: FileId,
    offset: BytePos,
) -> Option<&HirPattern> {
    if !span_covers(pat.span, file_id, offset) {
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
                        ast::ImplItem::Constant(c) if c.span == decl_span => {
                            return Some(c.name.span);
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
            let mut ty = ctx.display_ty(ty);
            if case.default_at(i).is_some() {
                ty.push_str(" = ...");
            }
            match case.labels.get(i).and_then(Option::as_deref) {
                Some(name) => format!("{name}: {ty}"),
                None => ty,
            }
        })
        .collect()
}

/// The type of the innermost expression at `pos`, if inference finished.
fn hir_ty_at_offset(snap: &AnalysisSnapshot, file_id: FileId, pos: BytePos) -> Option<Ty> {
    let func = find_enclosing_function(snap, file_id, pos)?;
    let (expr, _locals) = find_innermost_expr(func, file_id, pos)?;
    known(&expr.ty)
}

/// The type of `self`, a local or a module binding that `ident` names at `pos`.
fn lookup_ident_ty(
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
        let mut locals = func.locals.iter();
        if let Some(local) = locals.find(|l| !l.is_temporary && l.name == ident)
            && let Some(ty) = known(&local.ty)
        {
            return Some(ty);
        }
    }
    let binding = snap.ctx.modules.get(&mod_id)?.values.get(ident)?;
    known(&snap.ctx.module_lets.get(binding)?.ty)
}

fn known(ty: &Ty) -> Option<Ty> {
    (!ty.is_error() && !ty.contains_infer()).then(|| ty.clone())
}
