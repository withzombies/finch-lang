use std::collections::{BTreeMap, HashMap};

use finch_sema::{
    DefId, DiagnosticBag, ImportGraph, PackageAnalysis, PackageInput, SourceMap, SupportedTarget,
    WellKnown, analyze_loaded_package,
    collect::{DefInfo, DefKind, SemaContext},
    module_loader::{LoadedPackage, STDLIB_MODULES, embedded_stdlib_sources, load_package_for},
    presentation::format_func_sig,
    target_env_for,
};

use super::{
    Item, Kind, Module, native,
    source::{declaration, example, source_item},
};

type Modules = BTreeMap<String, Module>;

pub(super) fn load(target: SupportedTarget) -> Result<Modules, String> {
    let mut modules = BTreeMap::from([("prelude".to_owned(), Module::default())]);
    let mut imports = String::new();
    for &(name, id) in STDLIB_MODULES {
        imports.push_str(&format!("import {name}\n"));
        let mut module = Module::default();
        if let Some((_, files)) = embedded_stdlib_sources(id) {
            for &(path, text) in files {
                if !path.ends_with("_tests.finch") {
                    module
                        .examples
                        .insert(path.to_owned(), example(path, text)?);
                }
            }
        }
        modules.insert(name.to_owned(), module);
    }

    let (loaded, analysis) = analyze(target, imports)?;
    let catalog = Catalog {
        ctx: &analysis.ctx,
        map: &loaded.source_map,
        docs: native::docs()?,
        builtins: analysis
            .ctx
            .builtin_methods
            .iter()
            .flat_map(|(&owner, ids)| ids.iter().map(move |&id| (id, owner)))
            .collect(),
    };
    catalog.types(&mut modules)?;
    catalog.functions(&mut modules)?;
    catalog.implementations(&mut modules);
    Ok(modules)
}

/// Check every module of the standard library as one program.
pub(super) fn analyze(
    target: SupportedTarget,
    imports: String,
) -> Result<(LoadedPackage, PackageAnalysis), String> {
    let input = PackageInput::single_file("api.finch", imports);
    let mut diagnostics = DiagnosticBag::default();
    let loaded = load_package_for(
        &input,
        target_env_for(target),
        ImportGraph::Production,
        &mut diagnostics,
    );
    let analysis = analyze_loaded_package(&loaded, &mut diagnostics);
    if diagnostics.has_errors() {
        let errors = diagnostics
            .diagnostics()
            .iter()
            .filter(|d| d.is_error())
            .map(|d| d.message.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        return Err(format!("could not load the standard library\n{errors}"));
    }
    Ok((loaded, analysis))
}

pub(super) fn public(ctx: &SemaContext) -> impl Iterator<Item = &DefInfo> {
    ctx.defs.values().filter(|d| d.vis.is_pub())
}

struct Catalog<'a> {
    ctx: &'a SemaContext,
    map: &'a SourceMap,
    docs: HashMap<&'static str, &'static str>,
    builtins: HashMap<DefId, &'static str>,
}

impl Catalog<'_> {
    fn module(&self, def: &DefInfo) -> &str {
        &self.ctx.modules[&def.module_id].name
    }

    fn types(&self, modules: &mut Modules) -> Result<(), String> {
        for def in public(self.ctx) {
            let owner = self.ctx.module_lets.get(&def.id).and_then(|l| l.owner);
            if owner.is_some() {
                continue;
            }
            let kind = match def.kind {
                DefKind::Struct => Kind::Struct,
                DefKind::Class if self.ctx.classes[&def.id].is_actor => Kind::Actor,
                DefKind::Class => Kind::Class,
                DefKind::Opaque => Kind::Handle,
                DefKind::Trait => Kind::Trait,
                DefKind::Enum => Kind::Enum,
                DefKind::TypeAlias => Kind::Alias,
                DefKind::ModuleLet => Kind::Constant,
                _ => continue,
            };
            let mut item = if def.span.is_dummy() {
                Item::new(
                    kind,
                    &def.name,
                    native::type_signature(self.ctx, def),
                    self.note(&def.name)?,
                )
            } else {
                source_item(
                    self.map,
                    kind,
                    &def.name,
                    declaration(self.map, def.span),
                    def.span,
                )
            };
            self.fields_and_cases(def, &mut item);
            if def.span.is_dummy() {
                for member in &mut item.members {
                    let prefix = if member.kind == Kind::Case {
                        "case."
                    } else {
                        ""
                    };
                    member.doc = self.note(&format!("{}.{prefix}{}", def.name, member.name))?;
                }
            }
            for range in [WellKnown::Range, WellKnown::ClosedRange] {
                if def.id == range.def_id() {
                    native::range_properties(self.ctx, &mut item, range);
                }
            }
            let name = self.module(def);
            if let Some(module) = modules.get_mut(name) {
                module.add(item);
            }
        }
        if let Some(prelude) = modules.get_mut("prelude") {
            native::primitives(self.ctx, prelude);
        }
        Ok(())
    }

    fn fields_and_cases(&self, def: &DefInfo, item: &mut Item) {
        let ctx = self.ctx;
        for id in ctx.static_lets.get(&def.id).into_iter().flatten() {
            let constant = &ctx.module_lets[id];
            if constant.vis.is_pub() {
                item.members.push(source_item(
                    self.map,
                    Kind::Constant,
                    &constant.name,
                    declaration(self.map, constant.span),
                    constant.span,
                ));
            }
        }
        let parts = ctx
            .structs
            .get(&def.id)
            .map(|t| (&t.fields, &t.computed_props))
            .or_else(|| {
                ctx.classes
                    .get(&def.id)
                    .map(|t| (&t.fields, &t.computed_props))
            });
        if let Some((fields, computed)) = parts {
            for f in fields.iter().filter(|f| f.vis.is_pub()) {
                item.members.push(source_item(
                    self.map,
                    Kind::Field,
                    &f.name,
                    declaration(self.map, f.span),
                    f.span,
                ));
            }
            for p in computed.iter().filter(|p| p.vis.is_pub()) {
                item.members.push(source_item(
                    self.map,
                    Kind::Property,
                    &p.name,
                    declaration(self.map, p.span),
                    p.span,
                ));
            }
        }
        if let Some(en) = ctx.enums.get(&def.id) {
            for case in &en.cases {
                let mut sig = format!("case {}", case.name);
                if !case.payload.is_empty() {
                    let values = case
                        .payload
                        .iter()
                        .enumerate()
                        .map(|(i, ty)| {
                            let label = case.labels.get(i).and_then(Option::as_ref);
                            let mut ty = ctx.display_ty(ty);
                            if let Some(default) = case.default_at(i) {
                                let value = declaration(self.map, default.expr.span);
                                ty.push_str(&format!(" = {value}"));
                            }
                            label.map_or_else(|| ty.clone(), |l| format!("{l}: {ty}"))
                        })
                        .collect::<Vec<_>>();
                    sig.push_str(&format!("({})", values.join(", ")));
                }
                item.members.push(source_item(
                    self.map,
                    Kind::Case,
                    &case.name,
                    sig,
                    case.span,
                ));
            }
        }
        if let Some(tr) = ctx.traits.get(&def.id) {
            for ty in &tr.assoc_types {
                let sig = format!(
                    "associatedtype {}{}",
                    ty.name,
                    native::bounds(ctx, &ty.bounds)
                );
                item.members.push(source_item(
                    self.map,
                    Kind::AssociatedType,
                    &ty.name,
                    sig,
                    ty.span,
                ));
            }
        }
    }

    fn note(&self, key: &str) -> Result<String, String> {
        self.docs
            .get(key)
            .map(|s| s.to_string())
            .ok_or_else(|| format!("add `{key}` to stdlib/native-docs.tsv"))
    }

    fn functions(&self, modules: &mut Modules) -> Result<(), String> {
        for def in public(self.ctx) {
            let kind = match def.kind {
                DefKind::FreeFunc => Kind::Function,
                DefKind::Init | DefKind::SynthesizedInit => Kind::Initializer,
                DefKind::InherentMethod | DefKind::SynthesizedCopy => Kind::Method,
                DefKind::StaticMethod => Kind::Static,
                DefKind::TraitMethod => Kind::Requirement,
                _ => continue,
            };
            let Some(sig) = self.ctx.funcs.get(&def.id) else {
                // The callable tasks.Pool constructor is a type alias in the import scope.
                if def.name == "Pool"
                    && let Some(pool) = modules.get_mut("tasks").and_then(|m| m.owner("Pool"))
                {
                    pool.members.push(Item::new(
                        Kind::Initializer,
                        "init",
                        "tasks.Pool(limit: Int)".into(),
                        "Create a quota to reuse across `tasks.withPool` calls.".into(),
                    ));
                    continue;
                }
                return Err(format!("no signature for {}", def.name));
            };
            let kind = if sig.callable_key.is_property {
                Kind::Property
            } else {
                kind
            };
            let nominal = sig
                .owner_def
                .or(sig.trait_def)
                .and_then(|id| self.ctx.defs.get(&id));
            if nominal.is_some_and(|t| !t.vis.is_pub()) {
                continue;
            }
            let owner = self
                .builtins
                .get(&def.id)
                .copied()
                .or_else(|| nominal.map(|d| d.name.as_str()));
            let module_name = self.module(nominal.unwrap_or(def));
            let Some(module) = modules.get_mut(module_name) else {
                continue;
            };
            let mut item = if def.span.is_dummy() {
                let key = format!("{}.{}", owner.unwrap_or(module_name), def.name);
                let note = self.note(&key)?;
                Item::new(kind, &def.name, native::signature(self.ctx, sig), note)
            } else if matches!(
                def.kind,
                DefKind::SynthesizedInit | DefKind::SynthesizedCopy
            ) {
                let mut item = source_item(
                    self.map,
                    kind,
                    &def.name,
                    format_func_sig(self.ctx, sig),
                    def.span,
                );
                item.doc = if kind == Kind::Initializer {
                    "Construct a value from the fields shown here.".to_owned()
                } else {
                    "Return a copy with the supplied fields replaced. Omitted fields keep their values.".to_owned()
                };
                item
            } else {
                source_item(
                    self.map,
                    kind,
                    &def.name,
                    declaration(self.map, def.span),
                    def.span,
                )
            };
            item.selector = Some(sig.callable_key.selector_string());
            if let Some(name) = owner {
                let name = if name == "Dict" { "Dictionary" } else { name };
                let ty = module
                    .owner(name)
                    .ok_or_else(|| format!("missing type {module_name}.{name} for {}", def.name))?;
                ty.members.push(item);
            } else {
                // The module that reads numbers does not own `Int`.
                if let Some(ty) = &sig.owner_ty {
                    item.name = format!("{}.{}", self.ctx.display_ty(ty), item.name);
                }
                module.add(item);
            }
        }
        Ok(())
    }
}
mod implementations;
