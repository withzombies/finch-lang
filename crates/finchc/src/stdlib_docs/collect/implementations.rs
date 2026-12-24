//! Cross-link both directions. A caller can start with a trait and find its
//! concrete implementations, or start with a type and discover the methods
//! that come from its traits.

use super::{Catalog, Kind, Modules, source_item};
use crate::stdlib_docs::Link;
use finch_sema::{
    HirConformance, Ty, WellKnown,
    collect::{DefInfo, FuncSig},
    presentation::format_func_sig,
    traits::satisfies_builtin_trait,
};

impl Catalog<'_> {
    /// A concrete extension of a built-in such as `[UInt8]` must stay
    /// qualified. The conformance need not apply to arrays of other types.
    fn receiver<'a>(&'a self, ty: &'a Ty) -> Option<(&'a str, &'a str)> {
        if let Some(id) = ty.nominal_def() {
            let decl = self.ctx.defs.get(&id)?;
            return decl
                .vis
                .is_pub()
                .then(|| (self.module(decl), decl.name.as_str()));
        }
        Some((
            "prelude",
            match ty {
                Ty::Array(_) => "Array",
                Ty::Dict(..) => "Dictionary",
                Ty::Set(_) => "Set",
                Ty::Int(n) => n.as_str(),
                Ty::Bool => "Bool",
                Ty::Float64 => "Float64",
                Ty::String => "String",
                _ => return None,
            },
        ))
    }

    /// The compiler describes its own enums and ranges, so no `impl` records these.
    fn prelude_text(&self, modules: &mut Modules) {
        let Some(prelude) = modules.get_mut("prelude") else {
            return;
        };
        for def in super::public(self.ctx) {
            let args = vec![];
            let ty = if self.ctx.enums.contains_key(&def.id) {
                Ty::Enum { def: def.id, args }
            } else if self.ctx.opaques.contains_key(&def.id) {
                Ty::Opaque { def: def.id, args }
            } else {
                continue;
            };
            for (wanted, name) in [(WellKnown::Debug, "Debug"), (WellKnown::Display, "Display")] {
                if !satisfies_builtin_trait(&ty, wanted, |_, _| true) {
                    continue;
                }
                let Some(item) = prelude.owner(&def.name) else {
                    continue;
                };
                item.traits
                    .insert(Link::new("prelude", name, name.to_owned()));
                if let Some(tr) = prelude.owner(name) {
                    tr.implementors
                        .insert(Link::new("prelude", &def.name, def.name.clone()));
                }
            }
        }
    }

    pub(super) fn implementations(&self, modules: &mut Modules) {
        self.prelude_text(modules);
        for imp in &self.ctx.conformances {
            let Some((module, owner)) = self.receiver(&imp.target_ty) else {
                continue;
            };
            let Some(tr) = self.ctx.defs.get(&imp.trait_def).filter(|t| t.vis.is_pub()) else {
                continue;
            };
            let trait_module = self.module(tr);
            let ty = self.ctx.display_ty(&imp.target_ty);
            let qualify = |module: &str, other: &str, symbol: &str| {
                if module == other || module == "prelude" {
                    symbol.to_owned()
                } else {
                    format!("{module}.{symbol}")
                }
            };
            let receiver = qualify(module, trait_module, &ty);
            let Some(trait_item) = modules
                .get_mut(trait_module)
                .and_then(|m| m.owner(&tr.name))
            else {
                continue;
            };
            trait_item
                .implementors
                .insert(Link::new(module, owner, receiver));
            let Some(item) = modules.get_mut(module).and_then(|m| m.owner(owner)) else {
                continue;
            };
            let mut label = qualify(trait_module, module, &tr.name);
            if !imp.assoc_bindings.is_empty() {
                let args = imp
                    .assoc_bindings
                    .iter()
                    .map(|(n, t)| format!("{n} = {}", self.ctx.display_ty(t)))
                    .collect::<Vec<_>>();
                label.push_str(&format!(" ({})", args.join(", ")));
            }
            if matches!(
                imp.target_ty,
                Ty::Array(_) | Ty::Optional(_) | Ty::Dict(..) | Ty::Set(_)
            ) {
                label.push_str(&format!(" for {ty}"));
            }
            let link = Link::new(trait_module, &tr.name, label);
            item.traits.insert(link.clone());
            for &id in imp.method_impls.values() {
                let Some(sig) = self.ctx.funcs.get(&id) else {
                    continue;
                };
                let mut method = self.implementation(imp, tr, sig);
                method.traits.insert(link.clone());
                item.members.push(method);
            }
        }
    }

    fn implementation(
        &self,
        imp: &HirConformance,
        tr: &DefInfo,
        sig: &FuncSig,
    ) -> crate::stdlib_docs::Item {
        // The semantic signature also covers default and synthesized bodies,
        // which need not have their own source signature.
        let span = if imp.is_synthesized {
            imp.span
        } else {
            sig.span
        };
        let mut item = source_item(
            self.map,
            Kind::Implementation,
            &sig.name,
            format_func_sig(self.ctx, sig),
            span,
        );
        item.selector = Some(sig.callable_key.selector_string());
        if imp.is_synthesized {
            item.doc = "The compiler supplies this method for the declared conformance.".to_owned();
        } else if item.doc.is_empty() {
            item.doc = format!(
                "Implements `{}.{}`.",
                tr.name,
                sig.callable_key.selector_string()
            );
        }
        item
    }
}
