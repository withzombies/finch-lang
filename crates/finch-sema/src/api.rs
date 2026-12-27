//! The public declarations of a package as text, so that two releases of a
//! library can be compared. A name such as `feathers.Quill.longer(by:)` leads
//! to its declaration, `func longer(by: Int) -> Quill`.
//!
//! The listing is made so that a change which cannot break a user adds a
//! line, and one which can break a user removes or changes a line:
//!
//! - A parameter or field with a default is a line of its own, and is left
//!   out of the name and text of its function or initializer.
//! - An enum names its cases and a trait names the methods that an
//!   implementation must write, since a new one breaks a `match` or an `impl`.
//! - Names of parameters inside the function are left out.

use std::collections::BTreeMap;

use crate::hir::{HirGenericParam, HirWherePredicate, TypedPackage};
use crate::ids::CallableKey;
use crate::meta::{
    MetaFuncEntry, MetaParamEntry, MetaTraitEntry, MetaTraitRef, MetaTypeEntry, MetaTypeKind,
    ModuleSummary,
};
use crate::ty::Ty;

/// The name of each public declaration, and its text.
pub type Listing = BTreeMap<String, String>;

/// Lists what the modules of one package offer to other packages.
pub fn listing(pkg: &TypedPackage, modules: &[ModuleSummary]) -> Listing {
    let mut printer = Printer {
        pkg,
        out: Listing::new(),
    };
    for module in modules {
        printer.module(module);
    }
    printer.out
}

struct Printer<'a> {
    pkg: &'a TypedPackage,
    out: Listing,
}

impl Printer<'_> {
    fn add(&mut self, name: String, text: String) {
        match self.out.get_mut(&name) {
            // Two declarations can differ only in parameters with a default.
            Some(other) => {
                other.push_str(" | ");
                other.push_str(&text);
            }
            None => {
                self.out.insert(name, text);
            }
        }
    }

    fn ty(&self, ty: &Ty) -> String {
        self.pkg.display_ty(ty)
    }

    fn generics(&self, generics: &[HirGenericParam]) -> String {
        if generics.is_empty() {
            return String::new();
        }
        let one = |param: &HirGenericParam| {
            let bounds: Vec<String> = param.bounds.iter().map(|b| self.pkg.def_name(*b)).collect();
            if bounds.is_empty() {
                param.name.clone()
            } else {
                format!("{}: {}", param.name, bounds.join(" & "))
            }
        };
        let all: Vec<String> = generics.iter().map(one).collect();
        format!("<{}>", all.join(", "))
    }

    fn wheres(&self, predicates: &[HirWherePredicate]) -> String {
        if predicates.is_empty() {
            return String::new();
        }
        let one = |predicate: &HirWherePredicate| match predicate {
            HirWherePredicate::Equal { lhs, rhs } => {
                format!("{} == {}", self.ty(lhs), self.ty(rhs))
            }
            HirWherePredicate::Bound { ty, trait_def } => {
                format!("{}: {}", self.ty(ty), self.pkg.def_name(*trait_def))
            }
        };
        let all: Vec<String> = predicates.iter().map(one).collect();
        format!(" where {}", all.join(", "))
    }

    fn param(&self, param: &MetaParamEntry) -> String {
        let label = param.ext_label.as_deref().unwrap_or("_");
        let sending = if param.is_sending { "sending " } else { "" };
        let variadic = if param.is_variadic { "..." } else { "" };
        format!("{label}: {sending}{}{variadic}", self.ty(&param.ty))
    }

    fn module(&mut self, module: &ModuleSummary) {
        let at = module.identity.module_name.as_str();
        for entry in &module.types {
            self.a_type(at, entry);
        }
        for entry in &module.traits {
            let defaults: Vec<&CallableKey> = module
                .templates
                .iter()
                .filter(|t| t.is_trait_default && t.owner_type.as_deref() == Some(&entry.name))
                .map(|t| &t.callable_key)
                .collect();
            self.a_trait(at, entry, &defaults);
        }
        for entry in &module.functions {
            self.function(at, entry);
        }
        for entry in &module.constants {
            let ty = self.ty(&entry.ty);
            let (name, text) = match &entry.owner_type {
                Some(owner) => (
                    format!("{at}.{owner}.{}", entry.name),
                    format!("static let {}: {ty}", entry.name),
                ),
                None => (
                    format!("{at}.{}", entry.name),
                    format!("let {}: {ty}", entry.name),
                ),
            };
            self.add(name, text);
        }
        for entry in &module.conformances {
            let mut text = format!(
                "impl{} {} for {}{}",
                self.generics(&entry.generics),
                self.trait_name(&entry.trait_def),
                self.ty(&entry.target_ty),
                self.wheres(&entry.where_predicates)
            );
            let name = format!("{at}: {text}");
            for (assoc, ty) in &entry.assoc_bindings {
                text.push_str(&format!(", {assoc} = {}", self.ty(ty)));
            }
            self.add(name, text);
        }
    }

    fn a_type(&mut self, at: &str, entry: &MetaTypeEntry) {
        let name = format!("{at}.{}", entry.name);
        let generics = self.generics(&entry.generics);
        let head = match entry.kind {
            MetaTypeKind::Struct => "struct",
            MetaTypeKind::Class => "class",
            MetaTypeKind::Actor => "actor",
            MetaTypeKind::Enum => "enum",
            MetaTypeKind::TypeAlias => "typealias",
        };
        let conditions = self.wheres(&entry.where_predicates);
        let mut text = format!("{head} {}{generics}{conditions}", entry.name);
        if let Some(target) = &entry.alias_target {
            text.push_str(&format!(" = {}", self.ty(target)));
        }
        if entry.kind == MetaTypeKind::Enum {
            let cases: Vec<&str> = entry.cases.iter().map(|c| c.name.as_str()).collect();
            text.push_str(&format!(" {{ {} }}", cases.join(", ")));
        }
        self.add(name.clone(), text);

        let facts = &entry.facts;
        if facts.is_send || !facts.send_conditional_params.is_empty() {
            let params = &facts.send_conditional_params;
            let needs: Vec<&str> = params
                .iter()
                .filter_map(|&i| entry.generics.get(i).map(|g| g.name.as_str()))
                .collect();
            let text = if needs.is_empty() {
                format!("{} can be shared with other tasks", entry.name)
            } else {
                let needs = needs.join(" and ");
                format!(
                    "{} can be shared with other tasks if {needs} can",
                    entry.name
                )
            };
            self.add(format!("{name}: Send"), text);
        }

        let mut required = Vec::new();
        for field in &entry.fields {
            if !field.has_default {
                required.push((field.name.as_str(), self.ty(&field.ty)));
            }
            if field.is_pub {
                let word = if field.is_var { "var" } else { "let" };
                let text = format!("{word} {}: {}", field.name, self.ty(&field.ty));
                self.add(format!("{name}.{}", field.name), text);
            }
        }
        if entry.synthesized_init_pub {
            let labels: String = required
                .iter()
                .map(|(label, _)| format!("{label}:"))
                .collect();
            let params: Vec<String> = required
                .iter()
                .map(|(l, ty)| format!("{l}: {ty}"))
                .collect();
            let text = format!("init({}) -> {}", params.join(", "), entry.name);
            self.add(format!("{name}.init({labels})"), text);
        }
        for case in &entry.cases {
            let mut text = format!("case {}", case.name);
            if !case.payload.is_empty() {
                let label = |i: usize| case.labels.get(i).and_then(Option::as_deref).unwrap_or("_");
                let has_default = |i: usize| case.defaults.get(i).is_some_and(Option::is_some);
                let values: Vec<String> = case
                    .payload
                    .iter()
                    .enumerate()
                    .map(|(i, ty)| {
                        let default = if has_default(i) { " = ..." } else { "" };
                        format!("{}: {}{default}", label(i), self.ty(ty))
                    })
                    .collect();
                text.push_str(&format!("({})", values.join(", ")));
            }
            self.add(format!("{name}.{}", case.name), text);
        }
    }

    fn trait_name(&self, named: &MetaTraitRef) -> String {
        match named {
            MetaTraitRef::Local(def) => self.pkg.def_name(*def),
            MetaTraitRef::Named { name, .. } => name.clone(),
        }
    }

    fn a_trait(&mut self, at: &str, entry: &MetaTraitEntry, defaults: &[&CallableKey]) {
        let name = format!("{at}.{}", entry.name);
        let mut text = format!("trait {}", entry.name);
        if !entry.supertraits.is_empty() {
            let names: Vec<String> = entry
                .supertraits
                .iter()
                .map(|t| self.trait_name(t))
                .collect();
            text.push_str(&format!(": {}", names.join(" & ")));
        }
        let mut body: Vec<String> = entry
            .assoc_types
            .iter()
            .map(|a| format!("type {a}"))
            .collect();
        for method in &entry.methods {
            if !defaults.contains(&&method.callable_key) {
                let word = if method.callable_key.is_property {
                    "var"
                } else {
                    "func"
                };
                body.push(format!("{word} {}", called(&method.callable_key)));
            }
        }
        if !body.is_empty() {
            text.push_str(&format!(" {{ {} }}", body.join(", ")));
        }
        self.add(name.clone(), text);
        for method in &entry.methods {
            self.function_of(&name, method);
        }
    }

    fn function(&mut self, at: &str, entry: &MetaFuncEntry) {
        match &entry.owner_type {
            Some(owner) => self.function_of(&format!("{at}.{owner}"), entry),
            None => self.function_of(at, entry),
        }
    }

    /// One line for the function with the parameters that every call writes,
    /// and one line for each parameter that a call may leave out.
    fn function_of(&mut self, owner: &str, entry: &MetaFuncEntry) {
        if entry.callable_key.is_property {
            let text = format!("var {}: {}", entry.name, self.ty(&entry.ret_ty));
            self.add(format!("{owner}.{}", entry.name), text);
            return;
        }
        let (optional, required): (Vec<_>, Vec<_>) = entry
            .params
            .iter()
            .enumerate()
            .partition(|(_, param)| param.has_default);
        let labels: String = required
            .iter()
            .map(|(_, param)| format!("{}:", param.ext_label.as_deref().unwrap_or("_")))
            .collect();
        let name = format!("{owner}.{}({labels})", entry.name);
        let params: Vec<String> = required
            .iter()
            .map(|(_, param)| self.param(param))
            .collect();
        let word = if entry.is_static {
            "static func"
        } else {
            "func"
        };
        let mut text = format!(
            "{word} {}{}({})",
            entry.name,
            self.generics(&entry.generics),
            params.join(", ")
        );
        if entry.ret_ty != Ty::Void {
            text.push_str(&format!(" -> {}", self.ty(&entry.ret_ty)));
        }
        text.push_str(&self.wheres(&entry.where_predicates));
        self.add(name.clone(), text);
        for (position, param) in optional {
            let label = match &param.ext_label {
                Some(label) => format!("{label}:"),
                None => format!("argument {}", position + 1),
            };
            self.add(
                format!("{name} {label}"),
                format!("{} = ...", self.param(param)),
            );
        }
    }
}

/// `longer(by:times:)`
fn called(key: &CallableKey) -> String {
    if key.is_property {
        return key.base_name.clone();
    }
    let labels: String = key
        .labels
        .iter()
        .map(|label| format!("{}:", label.as_deref().unwrap_or("_")))
        .collect();
    format!("{}({labels})", key.base_name)
}
