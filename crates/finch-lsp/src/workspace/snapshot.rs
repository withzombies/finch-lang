//! Semantic + syntactic package snapshot (`AnalysisSnapshot`) with secondary lookup
//! indices and doc-comment extraction.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use finch_diagnostics::{Diagnostic, DiagnosticBag, FileId, SourceMap, Span};
use finch_sema::collect::{ComputedPropInfo, DefInfo, DefKind, SemaContext};
use finch_sema::{
    DefId, HirConformance, HirModule, ModuleId, PackageAnalysis, PackageInput, SemaConfig,
    analyze_loaded_package, module_loader, target_env_for,
};
use finch_syntax::ast::{self, ClassDecl, DeclKind, ImplItem, StructDecl};

use super::canonical_or_normalized;
use super::loader::{PackageLoadExtras, toolchain_path};
use crate::position::{file_uri_to_path, path_to_file_uri};
use crate::protocol::Location;

/// Complete semantic + syntactic snapshot for one Finch package.
pub struct AnalysisSnapshot {
    pub source_map: SourceMap,
    pub diagnostics: DiagnosticBag,
    /// Suggestions for exactly the source revision in this snapshot.
    pub lints: finch_lint::LintAnalysis,
    pub hir_modules: BTreeMap<ModuleId, HirModule>,
    pub ctx: SemaContext,
    pub ast_files: HashMap<FileId, ast::SourceFile>,
    /// Map from declaration/member span to its attached `///` doc comment.
    pub doc_comments: HashMap<Span, Arc<str>>,
    pub uri_to_file: HashMap<String, FileId>,
    pub file_to_uri: HashMap<FileId, String>,
    pub file_to_module: HashMap<FileId, ModuleId>,
    pub canonical_to_file: HashMap<PathBuf, FileId>,
    /// External Rust FFI module locations (pointing to `[rust.<pkg>]` in `finch.toml`).
    pub external_module_locations: HashMap<ModuleId, Location>,
    /// External Rust FFI type/function/method declaration locations in Rust `.rs` sources.
    pub external_def_locations: HashMap<DefId, Location>,
    /// Optional Rust `///` doc comments extracted for external Rust FFI items.
    pub external_def_docs: HashMap<DefId, String>,
    /// When set, `publishDiagnostics` scopes notifications strictly to this target URI
    /// (used for isolated `SingleFile`, `SingleDocument`, and `ManifestStandalone` targets
    /// so they never clobber diagnostics owned by other packages or library files).
    pub standalone_target_uri: Option<String>,
    /// File IDs that belong to embedded stdlib sources loaded on demand (never published
    /// as bogus workspace file diagnostics).
    pub embedded_stdlib_files: HashSet<FileId>,
    /// Secondary index: nominal target type `DefId` -> indices into `ctx.conformances`.
    pub conformances_by_type: HashMap<DefId, Vec<usize>>,
    /// Secondary index: non-dummy declaration `Span` -> sorted `DefId`s at that span.
    pub defs_by_span: HashMap<Span, Vec<DefId>>,
    /// Secondary index: computed property `DefId` -> nominal owner `DefId`.
    pub computed_prop_owners: HashMap<DefId, DefId>,
    /// Secondary index: `(ModuleId, c_symbol)` -> external FFI function `DefId`.
    pub ffi_funcs_by_symbol: HashMap<(ModuleId, String), DefId>,
}

impl AnalysisSnapshot {
    /// Looks up the [`FileId`] corresponding to a document `uri`.
    pub fn file_id_for_uri(&self, uri: &str) -> Option<FileId> {
        if let Some(&fid) = self.uri_to_file.get(uri) {
            return Some(fid);
        }
        if let Some(path) = file_uri_to_path(uri) {
            let canon = canonical_or_normalized(&path);
            if let Some(&fid) = self.canonical_to_file.get(&canon) {
                return Some(fid);
            }
        }
        None
    }

    /// Looks up the canonical URI for a [`FileId`].
    pub fn uri_for_file(&self, fid: FileId) -> Option<&str> {
        self.file_to_uri.get(&fid).map(String::as_str)
    }

    /// Looks up the [`ModuleId`] owning `fid`.
    pub fn module_for_file(&self, fid: FileId) -> Option<ModuleId> {
        self.file_to_module.get(&fid).copied()
    }

    /// Looks up a doc comment by declaration span.
    pub fn doc_for_span(&self, span: Span) -> Option<&str> {
        self.doc_comments.get(&span).map(Arc::as_ref)
    }

    /// O(1) lookup of [`DefInfo`] by [`DefId`].
    pub fn def_by_id(&self, def_id: DefId) -> Option<&DefInfo> {
        self.ctx.defs.get(&def_id)
    }

    /// Returns all trait conformances whose target nominal type is `def_id` in O(1) lookup.
    pub fn conformances_for_type(&self, def_id: DefId) -> impl Iterator<Item = &HirConformance> {
        self.conformances_by_type
            .get(&def_id)
            .into_iter()
            .flatten()
            .filter_map(|&idx| self.ctx.conformances.get(idx))
    }

    /// O(1) lookup of a declaration [`DefId`] matching either of `spans` and satisfying `kind`.
    pub fn find_def_at_spans(
        &self,
        spans: [Span; 2],
        kind: impl Fn(DefKind) -> bool,
    ) -> Option<DefId> {
        for span in spans {
            if let Some(ids) = self.defs_by_span.get(&span) {
                for &def_id in ids {
                    if let Some(info) = self.ctx.defs.get(&def_id)
                        && kind(info.kind)
                    {
                        return Some(def_id);
                    }
                }
            }
        }
        None
    }

    /// O(1) lookup of a computed property and its owner type name by property [`DefId`].
    pub fn computed_prop_by_def(&self, prop_def: DefId) -> Option<(&str, &ComputedPropInfo)> {
        let &owner_def = self.computed_prop_owners.get(&prop_def)?;
        if let Some(st) = self.ctx.structs.get(&owner_def)
            && let Some(prop) = st.computed_props.iter().find(|p| p.def_id == prop_def)
        {
            return Some((st.name.as_str(), prop));
        }
        if let Some(cl) = self.ctx.classes.get(&owner_def)
            && let Some(prop) = cl.computed_props.iter().find(|p| p.def_id == prop_def)
        {
            return Some((cl.name.as_str(), prop));
        }
        None
    }

    /// O(1) lookup of an external FFI function [`DefId`] by `(module_id, c_symbol)`.
    pub fn ffi_func_def(&self, module_id: ModuleId, c_symbol: &str) -> Option<DefId> {
        self.ffi_funcs_by_symbol
            .get(&(module_id, c_symbol.to_string()))
            .copied()
    }
}

/// Keep declarations, typed bodies and parsed files for editor queries.
pub fn run_full_analysis(
    input: &PackageInput,
    config: SemaConfig,
    preferred_uris: &HashMap<PathBuf, String>,
) -> AnalysisSnapshot {
    run_full_analysis_with_extras(input, config, preferred_uris, &PackageLoadExtras::default())
}

/// Run semantic analysis with loaded Rust FFI binding
/// metadata and error records attached to the resulting [`AnalysisSnapshot`].
pub fn run_full_analysis_with_extras(
    input: &PackageInput,
    config: SemaConfig,
    preferred_uris: &HashMap<PathBuf, String>,
    extras: &PackageLoadExtras,
) -> AnalysisSnapshot {
    run_full_analysis_with_extras_and_scope(
        input,
        config,
        preferred_uris,
        extras,
        None,
        Some(&finch_lint::LintConfig::default()),
    )
}

pub(super) fn run_full_analysis_with_extras_and_scope(
    input: &PackageInput,
    config: SemaConfig,
    preferred_uris: &HashMap<PathBuf, String>,
    extras: &PackageLoadExtras,
    standalone_target_uri: Option<String>,
    lint_config: Option<&finch_lint::LintConfig>,
) -> AnalysisSnapshot {
    let mut bag = DiagnosticBag::new();
    let target_env = target_env_for(config.target);

    let loaded = module_loader::load_editor_package(input, target_env, &mut bag);
    let PackageAnalysis {
        ctx,
        modules: hir_modules,
    } = analyze_loaded_package(&loaded, &mut bag);

    // Analysis only borrows the syntax trees, so the snapshot can own them.
    let mut ast_files = HashMap::new();
    let mut doc_comments = HashMap::new();
    let mut file_to_module = HashMap::new();
    for (mid, module) in loaded.modules {
        for file in module.files {
            file_to_module.insert(file.file, mid);
            collect_doc_comments_from_ast(&file, &loaded.source_map, &mut doc_comments);
            ast_files.insert(file.file, file);
        }
    }

    // Surface any `[rust.<pkg>]` bindgen errors directly on `import <pkg>` statements
    // instead of leaving only a generic unknown-module error.
    if !extras.rust_binding_errors.is_empty() {
        for ast_file in ast_files.values() {
            for decl in &ast_file.decls {
                if let DeclKind::Import(imp) = &decl.kind
                    && let Some(root_seg) = imp.path.segments.first()
                    && let Some(err_msg) = extras.rust_binding_errors.get(&root_seg.name)
                {
                    bag.emit(
                        Diagnostic::error(err_msg.clone())
                            .with_code("E0901")
                            .with_primary_label(
                                imp.path.span,
                                format!("`[rust.{}]` failed to load", root_seg.name),
                            ),
                    );
                }
            }
        }
    }

    // Index external Rust FFI module/type/function declaration locations & doc comments,
    // plus secondary O(1) snapshot indices for conformances, def spans, computed props, and FFI funcs.
    let mut external_module_locations: HashMap<ModuleId, Location> = HashMap::new();
    let mut external_def_locations: HashMap<DefId, Location> = HashMap::new();
    let mut external_def_docs: HashMap<DefId, String> = HashMap::new();
    let mut ffi_funcs_by_symbol: HashMap<(ModuleId, String), DefId> = HashMap::new();

    for (&mid, module) in &loaded.external_modules {
        if let Some(loc) = extras.rust_module_locations.get(&module.package_name) {
            external_module_locations.insert(mid, loc.clone());
        }
    }
    for (&def_id, op) in &ctx.opaques {
        if let Some(module) = loaded.external_modules.get(&op.module_id)
            && let Some((loc, doc)) = extras
                .rust_type_locations
                .get(&(module.package_name.clone(), op.name.clone()))
        {
            external_def_locations.insert(def_id, loc.clone());
            if let Some(d) = doc {
                external_def_docs.insert(def_id, d.clone());
            }
        }
    }
    for (&def_id, func_sig) in &ctx.funcs {
        if let Some(c_sym) = &func_sig.ffi_c_symbol {
            ffi_funcs_by_symbol.insert((func_sig.module_id, c_sym.clone()), def_id);
            if let Some((loc, doc)) = extras.rust_func_locations.get(c_sym) {
                external_def_locations.insert(def_id, loc.clone());
                if let Some(d) = doc {
                    external_def_docs.insert(def_id, d.clone());
                }
            }
        }
    }

    let mut conformances_by_type: HashMap<DefId, Vec<usize>> = HashMap::new();
    for (idx, conf) in ctx.conformances.iter().enumerate() {
        if let Some(def_id) = conf.target_ty.nominal_def() {
            conformances_by_type.entry(def_id).or_default().push(idx);
        }
    }

    let mut defs_by_span: HashMap<Span, Vec<DefId>> = HashMap::new();
    for (&def_id, info) in &ctx.defs {
        if !info.span.is_dummy() {
            defs_by_span.entry(info.span).or_default().push(def_id);
        }
    }
    for ids in defs_by_span.values_mut() {
        ids.sort_unstable();
    }

    let mut computed_prop_owners: HashMap<DefId, DefId> = HashMap::new();
    for (&owner_def, st) in &ctx.structs {
        for prop in &st.computed_props {
            computed_prop_owners.insert(prop.def_id, owner_def);
        }
    }
    for (&owner_def, cl) in &ctx.classes {
        for prop in &cl.computed_props {
            computed_prop_owners.insert(prop.def_id, owner_def);
        }
    }

    // Build URI <-> FileId maps from `loaded.source_map`.
    let mut uri_to_file = HashMap::new();
    let mut file_to_uri = HashMap::new();
    let mut canonical_to_file = HashMap::new();
    let mut embedded_stdlib_files = HashSet::new();

    for sf in loaded.source_map.files() {
        let fid = sf.id();
        let raw_name = sf.name();
        let is_embedded_std = raw_name.starts_with("stdlib/") && !Path::new(raw_name).is_absolute();
        if is_embedded_std {
            embedded_stdlib_files.insert(fid);
        }

        let (default_uri, maybe_path) = if raw_name
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("file:"))
        {
            (raw_name.to_string(), file_uri_to_path(raw_name))
        } else if raw_name.contains("://") || raw_name.starts_with("untitled:") {
            (raw_name.to_string(), None)
        } else {
            let p = if is_embedded_std {
                toolchain_path(raw_name)
            } else {
                PathBuf::from(raw_name)
            };
            (path_to_file_uri(&p), Some(p))
        };

        let mut uri = default_uri.clone();
        if let Some(p) = &maybe_path {
            let canon = canonical_or_normalized(p);
            if let Some(client_uri) = preferred_uris.get(&canon) {
                uri = client_uri.clone();
            }
            let canon_uri = path_to_file_uri(&canon);
            uri_to_file.insert(canon_uri, fid);
            canonical_to_file.insert(canon, fid);
        }
        uri_to_file.insert(default_uri, fid);
        uri_to_file.insert(uri.clone(), fid);
        file_to_uri.insert(fid, uri);
    }

    let mut lints = finch_lint::LintAnalysis::default();
    if let Some(lint_config) = lint_config
        && !bag.has_errors()
    {
        // Keep dependencies and the embedded standard library available for
        // resolution without publishing suggestions against their sources.
        let names: HashSet<_> = input
            .modules
            .iter()
            .filter(|m| {
                m.package_name
                    .as_ref()
                    .is_none_or(|name| name == &input.package_name)
            })
            .flat_map(|m| m.files.iter().map(|(name, _)| name.as_str()))
            .collect();
        let selected = loaded
            .source_map
            .files()
            .iter()
            .filter(|file| {
                names.contains(file.name()) && !embedded_stdlib_files.contains(&file.id())
            })
            .filter(|file| {
                standalone_target_uri
                    .as_ref()
                    .is_none_or(|uri| file_to_uri.get(&file.id()) == Some(uri))
            })
            .filter_map(|file| ast_files.get(&file.id()));
        lints = finch_lint::analyze_modules(
            &hir_modules,
            &ctx.conformances,
            &ctx.exit_summaries,
            &loaded.source_map,
            &lint_config.clone().with_target(config.target),
            selected,
        );
        if standalone_target_uri.is_some() {
            // The file may supply an import to an unchecked sibling.
            lints
                .fixes
                .retain(|fix| fix.code != finch_lint::LintCode::L0015);
        }
    }
    bag.sort_deterministic();

    AnalysisSnapshot {
        lints,
        source_map: loaded.source_map,
        diagnostics: bag,
        hir_modules,
        ctx,
        ast_files,
        doc_comments,
        uri_to_file,
        file_to_uri,
        file_to_module,
        canonical_to_file,
        external_module_locations,
        external_def_locations,
        external_def_docs,
        standalone_target_uri,
        embedded_stdlib_files,
        conformances_by_type,
        defs_by_span,
        computed_prop_owners,
        ffi_funcs_by_symbol,
    }
}

fn leading_doc_from_source(
    source_file: Option<&finch_diagnostics::SourceFile>,
    span: Span,
) -> Option<String> {
    let sf = source_file?;
    if span.is_dummy() {
        return None;
    }
    let prefix = sf.source().get(..span.start.to_usize())?;
    let mut all_lines = prefix.split('\n');
    // Discard the partial line containing `span.start` (indentation / attributes on the same line).
    let current_line_prefix = all_lines.next_back()?;
    if !current_line_prefix.trim().is_empty() && !current_line_prefix.trim_start().starts_with('@')
    {
        return None;
    }

    let mut doc_lines = Vec::new();
    for raw_line in all_lines.rev() {
        let trimmed = raw_line.trim_end_matches('\r').trim_start();
        if trimmed.starts_with('@') {
            continue;
        }
        if let Some(after) = trimmed.strip_prefix("///")
            && !after.starts_with('/')
        {
            doc_lines.push(after.strip_prefix(' ').unwrap_or(after));
            continue;
        }
        break;
    }
    if doc_lines.is_empty() {
        None
    } else {
        doc_lines.reverse();
        Some(doc_lines.join("\n"))
    }
}

fn collect_doc_comments_from_ast(
    sf: &ast::SourceFile,
    source_map: &SourceMap,
    out: &mut HashMap<Span, Arc<str>>,
) {
    let src_file = source_map.get(sf.file);
    let resolve_doc = |doc: Option<&String>, span: Span| -> Option<Arc<str>> {
        match doc {
            Some(d) if !d.is_empty() && !d.bytes().all(|b| b == b'\n') => {
                Some(Arc::from(d.as_str()))
            }
            Some(_) => leading_doc_from_source(src_file, span)
                .map(|recovered| Arc::from(recovered.as_str()))
                .or_else(|| doc.map(|d| Arc::from(d.as_str()))),
            None => None,
        }
    };

    for decl in &sf.decls {
        let outer: Option<Arc<str>> = resolve_doc(decl.doc.as_ref(), decl.span);
        if let Some(doc) = &outer {
            out.insert(decl.span, Arc::clone(doc));
        }
        // Both the whole declaration and its name share one `Arc<str>` allocation.
        let mut insert_pair = |doc: Option<&String>, use_outer: bool, span: Span, name: Span| {
            let shared =
                resolve_doc(doc, span).or_else(|| if use_outer { outer.clone() } else { None });
            if let Some(shared) = shared {
                out.insert(span, Arc::clone(&shared));
                out.insert(name, shared);
            }
        };
        match &decl.kind {
            DeclKind::Func(f) => insert_pair(f.doc.as_ref(), true, f.span, f.name.span),
            DeclKind::Struct(StructDecl {
                doc,
                span,
                name,
                fields,
                computed_props,
                ..
            })
            | DeclKind::Class(ClassDecl {
                doc,
                span,
                name,
                fields,
                computed_props,
                ..
            }) => {
                insert_pair(doc.as_ref(), true, *span, name.span);
                for field in fields {
                    insert_pair(field.doc.as_ref(), false, field.span, field.name.span);
                }
                for prop in computed_props {
                    insert_pair(prop.doc.as_ref(), false, prop.span, prop.name.span);
                }
            }
            DeclKind::Enum(e) => {
                insert_pair(e.doc.as_ref(), true, e.span, e.name.span);
                for case in &e.cases {
                    insert_pair(case.doc.as_ref(), false, case.span, case.name.span);
                }
            }
            DeclKind::Trait(t) => {
                insert_pair(t.doc.as_ref(), true, t.span, t.name.span);
                for assoc in &t.assoc_types {
                    insert_pair(assoc.doc.as_ref(), false, assoc.span, assoc.name.span);
                }
                for m in &t.methods {
                    insert_pair(m.doc.as_ref(), false, m.span, m.name.span);
                }
            }
            DeclKind::Impl(imp) => {
                for item in &imp.items {
                    match item {
                        ImplItem::Init(init) => {
                            insert_pair(init.doc.as_ref(), false, init.span, init.span);
                        }
                        ImplItem::Method(m) => {
                            insert_pair(m.doc.as_ref(), false, m.span, m.name.span);
                        }
                        ImplItem::Constant(c) => {
                            insert_pair(c.doc.as_ref(), false, c.span, c.name.span);
                        }
                    }
                }
            }
            DeclKind::TypeAlias(ta) => insert_pair(ta.doc.as_ref(), true, ta.span, ta.name.span),
            DeclKind::ModuleLet(ml) => insert_pair(ml.doc.as_ref(), true, ml.span, ml.name.span),
            DeclKind::Import(_) | DeclKind::Error => {}
        }
    }
}
