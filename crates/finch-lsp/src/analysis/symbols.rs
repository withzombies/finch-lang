//! Hierarchical `textDocument/documentSymbol` and `workspace/symbol` providers.

use finch_diagnostics::{SourceFile, Span};
use finch_syntax::ast::{self, DeclKind, ImplItem, TypeKind};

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

fn member_symbols(
    source: &SourceFile,
    fields: &[ast::FieldDecl],
    properties: &[ast::ComputedPropDecl],
) -> Vec<DocumentSymbol> {
    let fields = fields.iter().map(|f| DocumentSymbol {
        name: f.name.name.clone(),
        detail: Some(render_type_expr(&f.ty)),
        ..symbol(source, SymbolKind::Field, f.span, f.name.span)
    });
    let properties = properties.iter().map(|p| DocumentSymbol {
        name: p.name.name.clone(),
        detail: Some(render_type_expr(&p.ty)),
        ..symbol(source, SymbolKind::Property, p.span, p.name.span)
    });
    fields.chain(properties).collect()
}

fn decl_to_document_symbol(src_file: &SourceFile, decl: &ast::Decl) -> Option<DocumentSymbol> {
    match &decl.kind {
        DeclKind::Struct(s) => {
            let children = member_symbols(src_file, &s.fields, &s.computed_props);
            Some(DocumentSymbol {
                name: s.name.name.clone(),
                detail: Some("struct".to_string()),
                children: (!children.is_empty()).then_some(children),
                ..symbol(src_file, SymbolKind::Struct, decl.span, s.name.span)
            })
        }
        DeclKind::Class(c) => {
            let children = member_symbols(src_file, &c.fields, &c.computed_props);
            Some(DocumentSymbol {
                name: c.name.name.clone(),
                detail: Some(if c.is_actor { "actor" } else { "class" }.to_string()),
                children: (!children.is_empty()).then_some(children),
                ..symbol(src_file, SymbolKind::Class, decl.span, c.name.span)
            })
        }
        DeclKind::Enum(e) => {
            let mut children = Vec::new();
            for case in &e.cases {
                let detail = if case.payload.is_empty() {
                    None
                } else {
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
                };
                children.push(DocumentSymbol {
                    name: case.name.name.clone(),
                    detail,
                    ..symbol(src_file, SymbolKind::EnumMember, case.span, case.name.span)
                });
            }
            Some(DocumentSymbol {
                name: e.name.name.clone(),
                detail: Some("enum".to_string()),
                children: (!children.is_empty()).then_some(children),
                ..symbol(src_file, SymbolKind::Enum, decl.span, e.name.span)
            })
        }
        DeclKind::Trait(t) => {
            let mut children = Vec::new();
            for assoc in &t.assoc_types {
                children.push(DocumentSymbol {
                    name: assoc.name.name.clone(),
                    detail: Some("associatedtype".to_string()),
                    ..symbol(
                        src_file,
                        SymbolKind::TypeParameter,
                        assoc.span,
                        assoc.name.span,
                    )
                });
            }
            for m in &t.methods {
                children.push(func_to_document_symbol(src_file, m, member_kind(m)));
            }
            Some(DocumentSymbol {
                name: t.name.name.clone(),
                detail: Some("trait".to_string()),
                children: (!children.is_empty()).then_some(children),
                ..symbol(src_file, SymbolKind::Interface, decl.span, t.name.span)
            })
        }
        DeclKind::Impl(imp) => {
            let target_str = render_type_expr(&imp.target_ty);
            let name = match &imp.trait_ref {
                Some(tr) => format!("impl {} for {target_str}", tr.path.dotted()),
                None => format!("impl {target_str}"),
            };
            let mut children = Vec::new();
            for item in &imp.items {
                match item {
                    ImplItem::Init(init) => {
                        let label = render_param_list_brief(&init.params);
                        children.push(DocumentSymbol {
                            name: format!("init{label}"),
                            ..symbol(src_file, SymbolKind::Constructor, init.span, init.span)
                        });
                    }
                    ImplItem::Method(m) => {
                        children.push(func_to_document_symbol(src_file, m, member_kind(m)));
                    }
                    ImplItem::Constant(c) => {
                        children.push(constant_symbol(src_file, c, c.span));
                    }
                }
            }
            Some(DocumentSymbol {
                name,
                children: (!children.is_empty()).then_some(children),
                ..symbol(src_file, SymbolKind::Object, decl.span, imp.target_ty.span)
            })
        }
        DeclKind::Func(f) => Some(func_to_document_symbol(src_file, f, SymbolKind::Function)),
        DeclKind::ModuleLet(ml) => Some(constant_symbol(src_file, ml, decl.span)),
        DeclKind::TypeAlias(ta) => Some(DocumentSymbol {
            name: ta.name.name.clone(),
            detail: Some(format!("= {}", render_type_expr(&ta.target))),
            ..symbol(src_file, SymbolKind::Interface, decl.span, ta.name.span)
        }),
        DeclKind::Import(_) | DeclKind::Error => None,
    }
}

fn constant_symbol(
    src_file: &SourceFile,
    binding: &ast::ModuleLetDecl,
    span: Span,
) -> DocumentSymbol {
    DocumentSymbol {
        name: binding.name.name.clone(),
        detail: binding.ty.as_ref().map(render_type_expr),
        ..symbol(src_file, SymbolKind::Constant, span, binding.name.span)
    }
}

/// A trait and its implementations keep properties beside their methods.
fn member_kind(member: &ast::FuncDecl) -> SymbolKind {
    if member.is_property {
        SymbolKind::Property
    } else {
        SymbolKind::Method
    }
}

fn func_to_document_symbol(
    src_file: &SourceFile,
    f: &ast::FuncDecl,
    kind: SymbolKind,
) -> DocumentSymbol {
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
    DocumentSymbol {
        name: f.name.name.clone(),
        detail: Some(detail),
        ..symbol(src_file, kind, f.span, f.name.span)
    }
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
    let mut push_if_match =
        |name: &str, kind: SymbolKind, span: finch_diagnostics::Span, parent: Option<&str>| {
            if !needle.is_empty() && !name.to_ascii_lowercase().contains(needle) {
                return;
            }
            let range = span_to_range(src_file, span);
            if !seen.insert((uri.to_string(), name.to_string(), range.start.line)) {
                return;
            }
            out.push(SymbolInformation {
                name: name.to_string(),
                kind: kind as u8,
                location: Location {
                    uri: uri.to_string(),
                    range,
                },
                container_name: parent.map(ToString::to_string),
            });
        };

    match &decl.kind {
        DeclKind::Struct(s) => {
            push_if_match(&s.name.name, SymbolKind::Struct, s.name.span, container);
            for field in &s.fields {
                push_if_match(
                    &field.name.name,
                    SymbolKind::Field,
                    field.name.span,
                    Some(&s.name.name),
                );
            }
        }
        DeclKind::Class(c) => {
            push_if_match(&c.name.name, SymbolKind::Class, c.name.span, container);
            for field in &c.fields {
                push_if_match(
                    &field.name.name,
                    SymbolKind::Field,
                    field.name.span,
                    Some(&c.name.name),
                );
            }
        }
        DeclKind::Enum(e) => {
            push_if_match(&e.name.name, SymbolKind::Enum, e.name.span, container);
            for case in &e.cases {
                push_if_match(
                    &case.name.name,
                    SymbolKind::EnumMember,
                    case.name.span,
                    Some(&e.name.name),
                );
            }
        }
        DeclKind::Trait(t) => {
            push_if_match(&t.name.name, SymbolKind::Interface, t.name.span, container);
            for m in &t.methods {
                push_if_match(
                    &m.name.name,
                    member_kind(m),
                    m.name.span,
                    Some(&t.name.name),
                );
            }
        }
        DeclKind::Impl(imp) => {
            let target_name = render_type_expr(&imp.target_ty);
            for item in &imp.items {
                let (name, kind) = match item {
                    ImplItem::Method(m) => (&m.name, member_kind(m)),
                    ImplItem::Constant(c) => (&c.name, SymbolKind::Constant),
                    ImplItem::Init(_) => continue,
                };
                push_if_match(&name.name, kind, name.span, Some(&target_name));
            }
        }
        DeclKind::Func(f) => {
            push_if_match(&f.name.name, SymbolKind::Function, f.name.span, container);
        }
        DeclKind::ModuleLet(ml) => {
            push_if_match(&ml.name.name, SymbolKind::Constant, ml.name.span, container);
        }
        DeclKind::TypeAlias(ta) => {
            push_if_match(
                &ta.name.name,
                SymbolKind::Interface,
                ta.name.span,
                container,
            );
        }
        DeclKind::Import(_) | DeclKind::Error => {}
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
