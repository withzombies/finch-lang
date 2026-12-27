//! Names that cannot stand for a value: a function with several forms, a
//! static function, a method without its receiver, a type or a module. The
//! message shows the code to write instead.

use super::*;

/// What stands before the dot in `compress.gzipString` or `Order.parse`.
enum Qualifier {
    Module(ModuleId),
    Type(DefId),
}

impl FnChecker<'_> {
    /// Every function that the plain name can mean in this module.
    pub(super) fn functions_named(&self, name: &str) -> Vec<DefId> {
        let modules = &self.ctx.modules;
        let mut found = Vec::new();
        for module in [self.module_id, ModuleId::PRELUDE] {
            let named = modules.get(&module).and_then(|m| m.funcs_by_base.get(name));
            found.extend(named.into_iter().flatten());
        }
        for def in self.imported_std_functions(name) {
            if !found.contains(&def) {
                found.push(def);
            }
        }
        found
    }

    /// The public functions with this plain name in the imported modules of
    /// the standard library.
    pub(super) fn imported_std_functions(&self, name: &str) -> Vec<DefId> {
        let modules = &self.ctx.modules;
        let imports = modules.get(&self.module_id).map(|own| &own.imports);
        let mut found = Vec::new();
        for module in imports.into_iter().flatten() {
            if *module == self.module_id || *module == ModuleId::PRELUDE {
                continue;
            }
            let std = modules
                .get(module)
                .filter(|scope| scope.package_id == PackageId::STD);
            for def in std
                .and_then(|scope| scope.funcs_by_base.get(name))
                .into_iter()
                .flatten()
            {
                if self.ctx.funcs.get(def).is_some_and(|f| f.vis.is_pub()) {
                    found.push(*def);
                }
            }
        }
        found
    }

    /// A plain name that no variable or single function has.
    pub(super) fn unusable_name(
        &mut self,
        name: &ast::Ident,
        expected: Option<&Ty>,
    ) -> Option<Diagnostic> {
        let forms = self.functions_named(&name.name);
        if let Some(form) = self.closest_form(&forms, None, expected) {
            return Some(
                Diagnostic::error(format!(
                    "cannot use `{}` as a value without its argument labels",
                    name.name
                ))
                .with_code("E0357")
                .with_primary_label(name.span, "the labels are part of the name")
                .with_help(format!("write `{}`", self.ctx.funcs[&form].callable_key)),
            );
        }
        let message = if self.imported_module(name).is_some() {
            "expected a value, found a module"
        } else if self.lookup_type_def_unqualified(name).is_some() {
            "expected a value, found a type"
        } else {
            return None;
        };
        Some(
            Diagnostic::error(message)
                .with_code("E0359")
                .with_primary_label(name.span, "call a function or select a member"),
        )
    }

    /// Report `receiver.name` or `receiver.name(_:)` if the receiver is a
    /// module or a type and not a value. The caller has already tried the
    /// forms that do have a value.
    pub(super) fn unusable_member(
        &mut self,
        receiver: &Expr,
        name: &ast::Ident,
        labels: Option<&[Option<String>]>,
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<HirExpr> {
        let owner = match self.qualifier(receiver)? {
            Ok(owner) => owner,
            Err(Reported) => return Some(HirExpr::error(span)),
        };
        let place = self.source_name(receiver)?;
        let forms: Vec<DefId> = match owner {
            Qualifier::Module(id) => (self.ctx.modules.get(&id))
                .and_then(|scope| scope.funcs_by_base.get(&name.name))
                .cloned()
                .unwrap_or_default(),
            Qualifier::Type(def) => (self.ctx.inherent_methods.get(&def))
                .into_iter()
                .flatten()
                .copied()
                .filter(|def| self.ctx.funcs[def].name == name.name)
                .collect(),
        };
        let visible: Vec<DefId> = forms
            .into_iter()
            .filter(|def| {
                let sig = &self.ctx.funcs[def];
                sig.module_id == self.module_id || sig.vis.is_pub()
            })
            .collect();
        let diagnostic = if let Some(form) = self.closest_form(&visible, labels, expected) {
            let sig = &self.ctx.funcs[&form];
            // A module function with one form is a value without its labels.
            let single = matches!(owner, Qualifier::Module(_)) && visible.len() == 1;
            let label = match owner {
                Qualifier::Module(_) if single => "leave out the labels here",
                Qualifier::Module(_) => "this name has several forms, so it needs a call",
                Qualifier::Type(_) if sig.is_static => "a static function needs a call",
                Qualifier::Type(_) => "a method needs a value before the dot",
            };
            let help = if single {
                format!("write `{place}.{}`", name.name)
            } else {
                format!("write a closure, as in `{}`", closure_calling(&place, sig))
            };
            Diagnostic::error(format!("cannot use `{place}.{}` as a value", name.name))
                .with_code("E0357")
                .with_primary_label(span, label)
                .with_help(help)
        } else if let Qualifier::Module(id) = owner
            && (self.ctx.modules.get(&id)).is_some_and(|m| m.types.contains_key(&name.name))
        {
            Diagnostic::error("expected a value, found a type")
                .with_code("E0359")
                .with_primary_label(span, "call a constructor or select a member")
        } else {
            let owner = match owner {
                Qualifier::Module(_) => "module",
                Qualifier::Type(_) => "type",
            };
            let message = format!("{owner} `{place}` has no visible member `{}`", name.name);
            Diagnostic::error(message)
                .with_code("E0337")
                .with_primary_label(name.span, "not found")
        };
        self.bag.emit(diagnostic);
        Some(HirExpr::error(span))
    }

    fn qualifier(&mut self, receiver: &Expr) -> Option<Result<Qualifier, Reported>> {
        let base = match &receiver.kind {
            ExprKind::TypeApply { target, .. } => target,
            _ => receiver,
        };
        if let Some(found) = self.qualified_type(base) {
            return Some(found.map(Qualifier::Type));
        }
        let ExprKind::Ident(name) = &base.kind else {
            return None;
        };
        let own = self.ctx.modules.get(&self.module_id);
        if self.lookup_local(&name.name).is_some()
            || own.is_some_and(|m| m.values.contains_key(&name.name))
        {
            return None;
        }
        if let Some(module) = self.imported_module(name) {
            return Some(Ok(Qualifier::Module(module)));
        }
        let def = self.lookup_type_def_unqualified(name)?;
        Some(Ok(Qualifier::Type(self.resolve_alias_def(def)?)))
    }

    fn source_name(&self, receiver: &Expr) -> Option<String> {
        match &receiver.kind {
            ExprKind::Ident(name) => Some(name.name.clone()),
            ExprKind::FieldAccess { receiver, field } => {
                Some(format!("{}.{}", self.source_name(receiver)?, field.name))
            }
            ExprKind::TypeApply { target, .. } => self.source_name(target),
            _ => None,
        }
    }

    /// The form with these labels, else one with as many parameters as the
    /// place expects, else the shortest.
    fn closest_form(
        &self,
        forms: &[DefId],
        labels: Option<&[Option<String>]>,
        expected: Option<&Ty>,
    ) -> Option<DefId> {
        if let Some(form) = labels.and_then(|l| resolve_selector_in_list(self.ctx, forms, l)) {
            return Some(form);
        }
        let count = |def: &DefId| self.ctx.funcs[def].params.len();
        let wanted = match expected {
            Some(Ty::Fn { params, .. }) => Some(params.len()),
            _ => None,
        };
        (forms.iter().copied()).min_by_key(|def| (Some(count(def)) != wanted, count(def)))
    }
}

/// `{ text in Int.parse(text) }`
fn closure_calling(place: &str, sig: &FuncSig) -> String {
    let has_receiver = !sig.is_static && sig.owner_def.is_some();
    let mut names = Vec::new();
    let mut arguments = Vec::new();
    for param in sig
        .params
        .iter()
        .filter(|p| p.default_expr.is_none() && p.default_const.is_none())
    {
        names.push(param.int_name.clone());
        arguments.push(match &param.ext_label {
            Some(label) => format!("{label}: {}", param.int_name),
            None => param.int_name.clone(),
        });
    }
    let place = if has_receiver {
        let taken = names.iter().any(|name| name == "value");
        let receiver = if taken { "receiver" } else { "value" };
        names.insert(0, receiver.to_string());
        receiver
    } else {
        place
    };
    let header = if names.is_empty() {
        String::new()
    } else {
        format!("{} in ", names.join(", "))
    };
    format!(
        "{{ {header}{place}.{}({}) }}",
        sig.name,
        arguments.join(", ")
    )
}
