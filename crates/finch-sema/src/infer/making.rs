//! A native collection where a type of a library stands, and the other way
//! round. The traits of `collections` decide what fits. No type is known by
//! its name.

use super::*;
use crate::hir::Vis;
use crate::language_forms::Form;
use crate::ty::TypeNames;

/// The labels that a value of `def` needs at least, as in `(name: ...)`, if
/// `module` can make one.
pub(super) fn required_arguments(
    ctx: &SemaContext,
    module: ModuleId,
    def: DefId,
) -> Option<Vec<Option<&str>>> {
    let is_visible = |home: ModuleId, vis: Vis| home == module || vis.is_pub();
    if let Some(inits) = ctx.explicit_inits.get(&def).filter(|i| !i.is_empty()) {
        let inits = inits.iter().filter_map(|id| ctx.funcs.get(id));
        let inits = inits.filter(|sig| is_visible(sig.module_id, sig.vis));
        let needed = inits.map(|sig| {
            let params = sig.params.iter();
            let params = params.filter(|p| {
                p.default_expr.is_none() && p.default_const.is_none() && !p.is_variadic
            });
            params.map(|p| p.ext_label.as_deref()).collect::<Vec<_>>()
        });
        return needed.min_by_key(Vec::len);
    }
    let (home, vis) = if let Some(info) = ctx.structs.get(&def) {
        (info.module_id, info.synthesized_ops.as_ref()?.vis)
    } else {
        let info = ctx.classes.get(&def)?;
        (info.module_id, Vis::Private)
    };
    is_visible(home, vis).then(|| {
        let fields = ctx.stored_fields(def).iter();
        let needed = fields.filter(|f| f.default_expr.is_none() && f.default_const.is_none());
        needed.map(|f| Some(f.name.as_str())).collect()
    })
}

/// `T()` is a constant: a struct without a handwritten `init` of which each
/// field has a default. In a default and in a module constant an empty
/// literal is this value. It is the only literal there that runs no function.
pub(super) fn is_made_empty(ctx: &SemaContext, module: ModuleId, def: DefId) -> bool {
    ctx.structs
        .get(&def)
        .is_some_and(|info| !info.has_explicit_init)
        && required_arguments(ctx, module, def).is_some_and(|needed| needed.is_empty())
}

/// `Deque<Int>` or `shop.Shelf<model.Item>`, as `module` can write it.
pub(super) fn path_in(ctx: &SemaContext, module: ModuleId, ty: &Ty) -> Option<String> {
    ty.nominal_def()?;
    let names = NamesIn { ctx, module };
    let is_out_of_reach = |part: &Ty| {
        part.nominal_def()
            .is_some_and(|def| names.path(def).is_none())
    };
    if ty.find_component(is_out_of_reach).is_some() {
        return None;
    }
    Some(ty.display_with(&names))
}

/// The names of types in one module, with a qualifier where it needs one.
struct NamesIn<'a> {
    ctx: &'a SemaContext,
    module: ModuleId,
}

impl NamesIn<'_> {
    /// No name if the module does not import the type's module.
    fn path(&self, def: DefId) -> Option<String> {
        let scope = self.ctx.modules.get(&self.module)?;
        let name = self.ctx.def_name(def);
        let near = [Some(scope), self.ctx.modules.get(&ModuleId::PRELUDE)];
        let mut near = near.into_iter().flatten();
        let near = near.find_map(|module| module.types.get(&name).copied());
        let imported = || self.ctx.lookup_imported_std_type(self.module, &name);
        if near.or_else(|| imported().ok().flatten()) == Some(def) {
            return Some(name);
        }
        let home = self.ctx.def_module(def)?;
        // `import folio.model` is in the table as `model` too, which is how
        // the program writes it.
        let names = scope.imported_names.iter().filter(|&(_, &id)| id == home);
        let (module, _) = names.min_by_key(|(name, _)| (name.matches('.').count(), *name))?;
        Some(format!("{module}.{name}"))
    }
}

impl TypeNames for NamesIn<'_> {
    fn name_of(&self, def: DefId) -> String {
        self.path(def).unwrap_or_else(|| self.ctx.def_name(def))
    }

    fn implies_send(&self, traits: &[DefId]) -> bool {
        self.ctx.implies_send(traits)
    }
}

/// `[]` or `[:]` as the program writes it.
const fn empty(form: Form) -> &'static str {
    if form.is_list() { "[]" } else { "[:]" }
}

impl FnChecker<'_> {
    /// Whether the call still has to find out the type parameter. A static method
    /// also asks for those of its type.
    pub(super) fn is_open(
        &self,
        sig: &FuncSig,
        id: TypeParamId,
        subst: &HashMap<TypeParamId, Ty>,
    ) -> bool {
        let outer = sig.outer_generics(self.ctx).iter();
        let mut asked = sig.generics.iter().chain(outer.filter(|_| sig.is_static));
        !subst.contains_key(&id) && asked.any(|generic| generic.id == id)
    }

    /// `from<S: Container>(_ items: S) where S.Item == T` learns `T` from the
    /// items. An argument that says it more directly has come first.
    pub(super) fn learn_from_conditions(
        &self,
        sig: &FuncSig,
        subst: &mut HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
    ) {
        for condition in &sig.where_predicates {
            let HirWherePredicate::Equal { lhs, rhs } = condition else {
                continue;
            };
            let Ty::Param { id, .. } = rhs else { continue };
            if !self.is_open(sig, *id, subst) {
                continue;
            }
            let item = lhs.substitute(subst, self_ty);
            let item = self.where_env.normalize(self.ctx, &item);
            if !item.contains_infer()
                && !item.contains_error()
                && !mentions_unbound_param(&item, &sig.generics)
            {
                subst.insert(*id, item);
            }
        }
    }

    /// An argument of a native method that takes an array, a dictionary or a
    /// set. Every other `Container` of the same items stands there as well and
    /// is copied first. A value that fits already stays as it is.
    pub(super) fn native_argument(
        &self,
        sig: &FuncSig,
        parameter: &Ty,
        value: HirExpr,
        subst: &mut HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
    ) -> HirExpr {
        let known = |subst: &HashMap<TypeParamId, Ty>| {
            let ty = parameter.substitute(subst, self_ty);
            self.where_env.normalize(self.ctx, &ty)
        };
        let wanted = known(subst);
        let form = match wanted {
            Ty::Array(_) | Ty::Set(_) => Form::List,
            Ty::Dict(..) => Form::Entries,
            _ => return value,
        };
        let ty = self.where_env.normalize(self.ctx, &value.ty);
        if ty.contains_error()
            || ty.is_never()
            || matches!((&wanted, &ty), (Ty::Array(_), Ty::Array(_)))
            || self.is_assignable(&wanted, &ty)
            || !self
                .ctx
                .builtin_methods
                .values()
                .any(|methods| methods.contains(&sig.def_id))
        {
            return value;
        }
        let Some(items) = self.form_method(Form::Items, &ty) else {
            return value;
        };
        // `Set.from(line)` learns its item from the argument.
        if let (Ty::Array(_), true) = (&wanted, mentions_unbound_param(&wanted, &sig.generics)) {
            self.unify_into_subst(parameter, &items.ret, subst);
        }
        let wanted = known(subst);
        let input = match &wanted {
            Ty::Dict(key, value) => Ty::array(Ty::tuple([(**key).clone(), (**value).clone()])),
            Ty::Set(item) => Ty::array((**item).clone()),
            other => other.clone(),
        };
        if !self.where_env.are_equal(self.ctx, &input, &items.ret) {
            return value;
        }
        let span = value.span;
        let array = HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: Some(Box::new(value)),
                target: items.target,
                args: vec![],
            },
            ty: items.ret,
            span,
        };
        if matches!(wanted, Ty::Array(_)) {
            return array;
        }
        self.make_from_literal(form, &wanted, array)
    }

    /// `[]` or `[:]` that does not say what it holds.
    pub(super) fn empty_literal(
        &mut self,
        form: Form,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let expected = expected.map(|ty| self.where_env.normalize(self.ctx, ty));
        // Another diagnostic explains a type with an error.
        if expected.as_ref().is_some_and(Ty::contains_error) {
            return HirExpr::error(span);
        }
        let Some(wanted) = expected.filter(|ty| !ty.contains_infer()) else {
            let (what, example) = if form.is_list() {
                ("element type of empty array", "[Int]")
            } else {
                ("key and value types of empty dictionary", "[String: Int]")
            };
            self.bag.emit(
                Diagnostic::error(format!("cannot infer {what} literal `{}`", empty(form)))
                    .with_code("E0353")
                    .with_primary_label(span, format!("add a type annotation such as `{example}`")),
            );
            return HirExpr::error(span);
        };
        let detail = format!(
            "expected `{}`, found `{}`",
            self.ctx.display_ty(&wanted),
            empty(form)
        );
        let error = Diagnostic::error(format!("type mismatch in empty literal: {detail}"))
            .with_code("E0371")
            .with_primary_label(span, detail);
        let error = match &wanted {
            Ty::Array(_) => error.with_help("an empty array is `[]`"),
            Ty::Dict(..) => error.with_help("an empty dictionary is `[:]`"),
            Ty::Optional(payload) if self.takes_literal(form, payload) => {
                error.with_suggestion(Suggestion::safe_fix(
                    format!("{}. `finch lint --fix` can do it", hints::WRAP),
                    wrapping::around(span, wrapping::INLINE).to_vec(),
                ))
            }
            _ => error.with_hint(self.without_literal(form, &wanted).as_deref()),
        };
        self.bag.emit(error);
        HirExpr::error(span)
    }

    fn takes_literal(&self, form: Form, wanted: &Ty) -> bool {
        self.form_method(form, wanted).is_some()
    }

    /// Say how to make a type that no literal makes.
    fn without_literal(&self, form: Form, wanted: &Ty) -> Option<String> {
        if !matches!(wanted, Ty::Struct { .. } | Ty::Class { .. })
            || self.takes_literal(form, wanted)
        {
            return None;
        }
        let def = wanted.nominal_def()?;
        let needed = required_arguments(self.ctx, self.module_id, def)?;
        let arguments = needed.into_iter().map(|label| match label {
            Some(label) => format!("{label}: ..."),
            None => "...".to_string(),
        });
        let arguments: Vec<_> = arguments.collect();
        let shown = self.ctx.display_ty(wanted);
        let path = path_in(self.ctx, self.module_id, wanted).unwrap_or_else(|| shown.clone());
        // The place names the type, so that its arguments are known.
        let path = path.split('<').next().unwrap_or(&path);
        Some(format!(
            "`{shown}` is not `{}`, so no literal makes one. Write `{path}({})`",
            form.of().name(),
            arguments.join(", ")
        ))
    }

    /// What turns an array or a dictionary into the type that is `expected`.
    pub(super) fn made_from(&self, expected: &Ty, value: &HirExpr) -> Option<Suggestion> {
        let wanted = self.where_env.normalize(self.ctx, expected);
        let found = self.where_env.normalize(self.ctx, &value.ty);
        if !matches!(wanted, Ty::Struct { .. } | Ty::Class { .. }) || wanted.contains_error() {
            return None;
        }
        let pairs = match &found {
            Ty::Dict(key, value) => {
                Some(Ty::array(Ty::tuple([(**key).clone(), (**value).clone()])))
            }
            Ty::Array(_) => None,
            _ => return None,
        };
        let input = pairs.as_ref().unwrap_or(&found);
        let fits = |form: Form| {
            let method = self.form_method(form, &wanted)?;
            let takes = method.params.first()?;
            self.where_env
                .are_equal(self.ctx, takes, input)
                .then_some(form)
        };
        let list = if pairs.is_none() {
            fits(Form::List)
        } else {
            None
        };
        let Some(form) = list.or_else(|| fits(Form::Entries)) else {
            let form = match value.kind {
                HirExprKind::ArrayLit(_) => Form::List,
                HirExprKind::DictLit(_) => Form::Entries,
                _ => return None,
            };
            return self.without_literal(form, &wanted).map(Suggestion::help);
        };
        let label = if form.is_list() { "items" } else { "entries" };
        let path = path_in(self.ctx, self.module_id, &wanted);
        let shown = path.clone().unwrap_or_else(|| self.ctx.display_ty(&wanted));
        let (given, ending) = match pairs {
            Some(_) => ("value.toArray()", ".toArray())"),
            None => ("...", ")"),
        };
        let help = format!("write `{shown}.from({label}: {given})`");
        // `.toArray()` would bind to the last operand of `a + b`.
        let is_primary = pairs.is_none()
            || matches!(
                value.kind,
                HirExprKind::Local(_) | HirExprKind::ModuleLet(_) | HirExprKind::FieldAccess { .. }
            );
        match path {
            Some(path) if is_primary && !value.span.is_dummy() => {
                let [opening, mut closing] =
                    wrapping::around(value.span, &format!("{path}.from({label}: "));
                closing.text = ending.to_string();
                Some(Suggestion::safe_fix(
                    format!("{help}. `finch lint --fix` can do it"),
                    vec![opening, closing],
                ))
            }
            _ => Some(Suggestion::help(help)),
        }
    }
}
