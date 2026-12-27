//! Hierarchical `textDocument/documentSymbol` and `workspace/symbol` providers.

use finch_diagnostics::{SourceFile, Span};
use finch_syntax::ast::{self, DeclKind, ItemParent, NamedItem, NamedItemKind, TypeKind};

use crate::analysis::clamp_selection_range;
use crate::position::span_to_range;
use crate::protocol::{DocumentSymbol, Location, SymbolInformation, SymbolKind};
use crate::workspace::AnalysisSnapshot;

/// Computes hierarchical [`DocumentSymbol`] entries for `uri` in `snap`.
pub fn document_symbols(snap: &AnalysisSnapshot, uri: &str) -> Vec<DocumentSymbol> {
    let Some(file_id) = snap.file_id_for_uri(uri) else {
        return Vec::new();
    };
    let Some(src_file) = snap.source_map.get(file_id) else {
        return Vec::new();
    };
    let Some(ast_file) = snap.ast_files.get(&file_id) else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for decl in &ast_file.decls {
        if let Some(sym) = decl_to_document_symbol(src_file, decl) {
            out.push(sym);
        }
    }
    out
}

/// Computes flat [`SymbolInformation`] entries across all snapshots matching `query`
/// (case-insensitive substring filter).
pub fn workspace_symbols(
    snapshots: &[std::sync::Arc<AnalysisSnapshot>],
    query: &str,
) -> Vec<SymbolInformation> {
    let needle = query.to_ascii_lowercase();
    let mut results = Vec::new();
    let mut seen_keys = std::collections::HashSet::new();

    for snap in snapshots {
        for (&file_id, ast_file) in &snap.ast_files {
            let Some(src_file) = snap.source_map.get(file_id) else {
                continue;
            };
            let Some(uri) = snap.uri_for_file(file_id) else {
                continue;
            };
            let container = snap
                .module_for_file(file_id)
                .and_then(|mid| snap.ctx.modules.get(&mid))
                .map(|m| m.name.clone());

            for decl in &ast_file.decls {
                collect_workspace_symbols_from_decl(
                    src_file,
                    uri,
                    container.as_deref(),
                    decl,
                    &needle,
                    &mut seen_keys,
                    &mut results,
                );
            }
        }
    }

    results.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then(a.location.uri.cmp(&b.location.uri))
    });
    results
}

/// An unnamed symbol with no detail or children.
fn symbol(source: &SourceFile, kind: SymbolKind, whole: Span, name: Span) -> DocumentSymbol {
    let range = span_to_range(source, whole);
    DocumentSymbol {
        name: String::new(),
        detail: None,
        kind: kind as u8,
        range,
        selection_range: clamp_selection_range(range, span_to_range(source, name)),
        children: None,
    }
}

fn decl_to_document_symbol(src_file: &SourceFile, decl: &ast::Decl) -> Option<DocumentSymbol> {
    let mut items = decl.named_items().into_iter();
    let mut root = if let DeclKind::Impl(imp) = &decl.kind {
        let target_str = render_type_expr(&imp.target_ty);
        let name = match &imp.trait_ref {
            Some(tr) => format!("impl {} for {target_str}", tr.path.dotted()),
            None => format!("impl {target_str}"),
        };
        DocumentSymbol {
            name,
            ..symbol(src_file, SymbolKind::Object, decl.span, imp.target_ty.span)
        }
    } else {
        item_symbol(src_file, &items.next()?)
    };
    let children: Vec<DocumentSymbol> = items.map(|item| item_symbol(src_file, &item)).collect();
    root.children = (!children.is_empty()).then_some(children);
    Some(root)
}

/// One declaration or member, without its children.
fn item_symbol(src_file: &SourceFile, item: &NamedItem<'_>) -> DocumentSymbol {
    use NamedItemKind as K;
    let detail = match item.kind {
        K::Struct(_) => Some("struct".to_string()),
        K::Class(c) => Some(if c.is_actor { "actor" } else { "class" }.to_string()),
        K::Enum(_) => Some("enum".to_string()),
        K::Trait(_) => Some("trait".to_string()),
        K::AssocType(_) => Some("associatedtype".to_string()),
        K::TypeAlias(alias) => Some(format!("= {}", render_type_expr(&alias.target))),
        K::ModuleLet(c) | K::Constant(c) => c.ty.as_ref().map(render_type_expr),
        K::Field(f) => Some(render_type_expr(&f.ty)),
        K::ComputedProp(p) => Some(render_type_expr(&p.ty)),
        K::Case(case) => case_detail(case),
        K::Func(f) | K::TraitMethod(f) | K::Method(f) => Some(func_detail(f)),
        K::Init(_) => None,
    };
    let name = match (item.kind, item.name) {
        (K::Init(init), _) => format!("init{}", render_param_list_brief(&init.params)),
        (_, name) => name.map(|name| name.name.clone()).unwrap_or_default(),
    };
    let kind = symbol_kind(item.kind);
    DocumentSymbol {
        name,
        detail,
        ..symbol(src_file, kind, item.span, item.name_span())
    }
}

fn symbol_kind(item: NamedItemKind<'_>) -> SymbolKind {
    use NamedItemKind as K;
    match item {
        K::Func(_) => SymbolKind::Function,
        K::Struct(_) => SymbolKind::Struct,
        K::Class(_) => SymbolKind::Class,
        K::Enum(_) => SymbolKind::Enum,
        K::Trait(_) | K::TypeAlias(_) => SymbolKind::Interface,
        K::ModuleLet(_) | K::Constant(_) => SymbolKind::Constant,
        K::Field(_) => SymbolKind::Field,
        K::ComputedProp(_) => SymbolKind::Property,
        K::Case(_) => SymbolKind::EnumMember,
        K::AssocType(_) => SymbolKind::TypeParameter,
        // A trait and its implementations keep properties beside their methods.
        K::TraitMethod(m) | K::Method(m) if m.is_property => SymbolKind::Property,
        K::TraitMethod(_) | K::Method(_) => SymbolKind::Method,
        K::Init(_) => SymbolKind::Constructor,
    }
}

fn case_detail(case: &ast::EnumCaseDecl) -> Option<String> {
    if case.payload.is_empty() {
        return None;
    }
    let tys: Vec<String> = case
        .payload
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let mut ty = render_type_expr(t);
            if case.defaults.get(i).is_some_and(Option::is_some) {
                ty.push_str(" = ...");
            }
            match case.labels.get(i).and_then(Option::as_ref) {
                Some(label) => format!("{}: {ty}", label.name),
                None => ty,
            }
        })
        .collect();
    Some(format!("({})", tys.join(", ")))
}

fn func_detail(f: &ast::FuncDecl) -> String {
    let mut detail = String::new();
    if !f.is_property {
        detail = render_param_list_brief(&f.params);
    }
    if let Some(ret) = &f.ret_ty {
        if !f.is_property {
            detail.push_str(" -> ");
        }
        detail.push_str(&render_type_expr(ret));
    }
    if f.is_test {
        detail = format!("@Test {detail}");
    }
    detail
}

fn collect_workspace_symbols_from_decl(
    src_file: &SourceFile,
    uri: &str,
    container: Option<&str>,
    decl: &ast::Decl,
    needle: &str,
    seen: &mut std::collections::HashSet<(String, String, u32)>,
    out: &mut Vec<SymbolInformation>,
) {
    for item in decl.named_items() {
        let Some(name) = item.name else {
            continue;
        };
        if !needle.is_empty() && !name.name.to_ascii_lowercase().contains(needle) {
            continue;
        }
        let range = span_to_range(src_file, name.span);
        if !seen.insert((uri.to_string(), name.name.clone(), range.start.line)) {
            continue;
        }
        let container_name = match item.parent {
            ItemParent::Module => container.map(ToString::to_string),
            ItemParent::Type(owner) => Some(owner.name.clone()),
            ItemParent::Impl(imp) => Some(render_type_expr(&imp.target_ty)),
        };
        out.push(SymbolInformation {
            name: name.name.clone(),
            kind: symbol_kind(item.kind) as u8,
            location: Location {
                uri: uri.to_string(),
                range,
            },
            container_name,
        });
    }
}

fn render_param_list_brief(params: &[ast::Param]) -> String {
    let parts: Vec<String> = params
        .iter()
        .map(|p| match &p.ext_label {
            ast::ParamLabel::SameAsName => format!("{}:", p.int_name.name),
            ast::ParamLabel::Explicit(lbl) => format!("{}:", lbl.name),
            ast::ParamLabel::Omitted(_) => "_:".to_string(),
        })
        .collect();
    format!("({})", parts.join(""))
}

fn render_type_expr(ty: &ast::TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Path { segments } => {
            let parts: Vec<String> = segments
                .iter()
                .map(|seg| {
                    if seg.args.is_empty() {
                        seg.name.name.clone()
                    } else {
                        let rendered: Vec<String> = seg.args.iter().map(render_type_expr).collect();
                        format!("{}<{}>", seg.name.name, rendered.join(", "))
                    }
                })
                .collect();
            parts.join(".")
        }
        TypeKind::Optional(inner) => match inner.kind {
            TypeKind::Func { .. } => format!("({})?", render_type_expr(inner)),
            _ => format!("{}?", render_type_expr(inner)),
        },
        TypeKind::Array(elem) => format!("[{}]", render_type_expr(elem)),
        TypeKind::Dict { key, value } => {
            format!("[{}: {}]", render_type_expr(key), render_type_expr(value))
        }
        TypeKind::Tuple(elems) => {
            let parts: Vec<String> = elems
                .iter()
                .map(|e| match &e.label {
                    Some(l) => format!("{}: {}", l.name, render_type_expr(&e.ty)),
                    None => render_type_expr(&e.ty),
                })
                .collect();
            format!("({})", parts.join(", "))
        }
        TypeKind::Func {
            params,
            ret,
            bounds,
        } => {
            let ps: Vec<String> = params.iter().map(render_type_expr).collect();
            let plain = format!("({}) -> {}", ps.join(", "), render_type_expr(ret));
            if bounds.is_empty() {
                return plain;
            }
            let parts: Vec<String> = bounds.iter().map(|b| b.path.dotted()).collect();
            format!("({plain}) & {}", parts.join(" & "))
        }
        TypeKind::Existential(bounds) => {
            let parts: Vec<String> = bounds.iter().map(|b| b.path.dotted()).collect();
            format!("any {}", parts.join(" & "))
        }
        TypeKind::Error => "<error>".to_string(),
    }
}
