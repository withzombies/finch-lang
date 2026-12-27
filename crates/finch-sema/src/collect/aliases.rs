//! Local aliases can refer to later aliases, including inside type arguments.
//! Imported modules have already been visited in dependency order.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};
use finch_syntax::ast::visit::{self, Visitor};
use finch_syntax::ast::{Decl, DeclKind, TypeAliasDecl, TypeExpr, TypeKind};

use super::SemaContext;
use super::types::collect_type_alias;
use crate::graph::Dependencies;
use crate::ids::{DefId, ModuleId, PackageId};
use crate::ty::BuiltinType;

struct References<'a> {
    names: &'a HashMap<String, DefId>,
    alias: &'a TypeAliasDecl,
    edges: Vec<(DefId, Span)>,
}

impl<'ast> Visitor<'ast> for References<'_> {
    fn visit_type(&mut self, ty: &'ast TypeExpr) {
        if let TypeKind::Path { segments } = &ty.kind
            && let Some(first) = segments.first()
            && let Some(&id) = self.names.get(&first.name.name)
            && BuiltinType::from_name(&first.name.name).is_none()
            && !self
                .alias
                .generics
                .iter()
                .any(|p| p.name.name == first.name.name)
        {
            self.edges.push((id, first.name.span));
        }
        visit::walk_type(self, ty);
    }
}

pub(super) fn collect<'src>(
    ctx: &mut SemaContext,
    mid: ModuleId,
    package: PackageId,
    decls: impl Iterator<Item = &'src Decl>,
    bag: &mut DiagnosticBag,
) {
    ctx.show_tests();
    let Some(module) = ctx.modules.get(&mid) else {
        return;
    };
    let mut aliases = BTreeMap::new();
    for decl in decls {
        if let DeclKind::TypeAlias(alias) = &decl.kind
            && let Some(&id) = module.types.get(&alias.name.name)
        {
            let mut refs = References {
                names: &module.types,
                alias,
                edges: Vec::new(),
            };
            refs.visit_type(&alias.target);
            aliases.insert(id, (alias, refs.edges));
        }
    }
    if aliases.is_empty() {
        return;
    }
    let (graph, order) = Dependencies::in_order(aliases.keys().copied(), |id| {
        aliases
            .get(&id)
            .into_iter()
            .flat_map(|(_, edges)| edges.iter().map(|&(to, _)| to))
    });
    for cycle in graph.cycles {
        let Some(&root) = cycle.first() else { continue };
        let name = &aliases[&root].0.name;
        // Find the use that closes this cycle, including a direct self reference.
        let site = cycle
            .iter()
            .flat_map(|id| &aliases[id].1)
            .find_map(|&(id, span)| (id == root).then_some(span))
            .unwrap_or(name.span);
        bag.emit(
            Diagnostic::error(format!("recursive type alias `{}`", name.name))
                .with_code(codes::E0375)
                .with_primary_label(site, "expanding this alias leads back to itself")
                .with_secondary_label(name.span, "alias declared here")
                .with_help("give the recursive type its own declaration"),
        );
    }
    for id in order {
        if let Some((alias, _)) = aliases.get(&id) {
            collect_type_alias(ctx, mid, package, alias, bag);
        }
    }
}
