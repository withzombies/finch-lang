//! A native collection where a type of a library stands, and the other way
//! round. The traits of `collections` decide what fits. No type is known by
//! its name.

use finch_diagnostics::TextEdit;

use super::literals::{set_of, written_form};
use super::*;
use crate::language_forms::Form;
use crate::ty::TypeNames;

/// The labels that a value of `def` needs at least, as in `(name: ...)`, if
/// `module` can make one.
pub(super) fn required_arguments(
    ctx: &SemaContext,
    module: ModuleId,
    def: DefId,
) -> Option<Vec<Option<&str>>> {
    if let Some(inits) = ctx.explicit_inits.get(&def).filter(|i| !i.is_empty()) {
        let inits = inits.iter().filter_map(|id| ctx.funcs.get(id));
        let inits = inits.filter(|sig| ctx.can_see(sig.vis, sig.module_id, module));
        let needed = inits.map(|sig| {
            let params = sig.params.iter();
            let params = params.filter(|p| !p.has_default() && !p.is_variadic);
            params.map(|p| p.ext_label.as_deref()).collect::<Vec<_>>()
        });
        return needed.min_by_key(Vec::len);
    }
    let record = ctx.record(def)?;
    let vis = record.memberwise.as_ref()?.vis;
    ctx.can_see(vis, record.module_id, module).then(|| {
        let needed = record.fields.iter().filter(|f| !f.has_default());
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
        if let TypeLookup::Module(found) | TypeLookup::Prelude(found) | TypeLookup::StdImport(found) =
            self.ctx.lookup_unqualified_type(self.module, &name)
            && found == def
        {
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

/// `[]`, `[:]` or `#{}` as the program writes it.
const fn empty(form: Form) -> &'static str {
    match form {
        Form::Entries => "[:]",
        Form::Members => "#{}",
        _ => "[]",
    }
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
        &mut self,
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
        let Some(form) = Form::native(&wanted) else {
            return value;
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
                names: CallNames::default(),
            },
            ty: items.ret,
            span,
        };
        match form {
            Form::List => array,
            Form::Members => set_of(array),
            _ => self.make_from_literal(form, &wanted, array),
        }
    }

    /// `[]`, `[:]` or `#{}` that does not say what it holds.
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
            let (what, example) = match form {
                Form::Entries => ("key and value types of empty dictionary", "[String: Int]"),
                Form::Members => ("element type of empty set", "Set<Int>"),
                _ => ("element type of empty array", "[Int]"),
            };
            self.bag.emit(
                Diagnostic::error(format!("cannot infer {what} literal `{}`", empty(form)))
                    .with_code(codes::E0353)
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
            .with_code(codes::E0371)
            .with_primary_label(span, detail);
        let forms = [Form::Members, Form::List, Form::Entries];
        let fitting = |ty: &Ty| forms.into_iter().find(|&form| self.takes_literal(form, ty));
        let error = match &wanted {
            Ty::Optional(payload) if self.takes_literal(form, payload) => {
                error.with_suggestion(Suggestion::safe_fix(
                    format!("{}. `finch lint --fix` can do it", hints::WRAP),
                    wrapping::around(span, wrapping::INLINE).to_vec(),
                ))
            }
            Ty::Optional(payload) if fitting(payload).is_some() => error.with_hint(
                fitting(payload)
                    .map(|form| format!("write `.some({})`", empty(form)))
                    .as_deref(),
            ),
            _ => match fitting(&wanted) {
                Some(form) => {
                    let shown = match form {
                        _ if Form::native(&wanted).is_none() => {
                            format!("an empty `{}`", self.ctx.display_ty(&wanted))
                        }
                        Form::Entries => "an empty dictionary".to_string(),
                        Form::Members => "an empty set".to_string(),
                        _ => "an empty array".to_string(),
                    };
                    let text = empty(form);
                    error.with_suggestion(Suggestion::safe_fix(
                        format!("{shown} is `{text}`. `finch lint --fix` can do it"),
                        vec![TextEdit {
                            span,
                            text: text.to_string(),
                        }],
                    ))
                }
                None => error.with_hint(self.without_literal(form, &wanted).as_deref()),
            },
        };
        self.bag.emit(error);
        HirExpr::error(span)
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

    /// What turns an array, a dictionary or a set into the type that is `expected`.
    pub(super) fn made_from(&self, expected: &Ty, value: &HirExpr) -> Option<Suggestion> {
        let wanted = self.where_env.normalize(self.ctx, expected);
        let found = self.where_env.normalize(self.ctx, &value.ty);
        if let Some(brackets) = self.rebracketed(&wanted, value) {
            return Some(brackets);
        }
        if !matches!(wanted, Ty::Struct { .. } | Ty::Class { .. }) || wanted.contains_error() {
            return None;
        }
        let written = Form::native(&found)?;
        // Another collection than an array first gives its items.
        let (input, is_array) = match &found {
            Ty::Dict(key, value) => (
                Ty::array(Ty::tuple([(**key).clone(), (**value).clone()])),
                false,
            ),
            Ty::Set(item) => (Ty::array((**item).clone()), false),
            _ => (found.clone(), true),
        };
        let fits = |form: &Form| {
            let method = self.form_method(*form, &wanted);
            let takes = method.as_ref().and_then(|method| method.params.first());
            takes.is_some_and(|takes| self.where_env.are_equal(self.ctx, takes, &input))
        };
        let forms: &[Form] = match written {
            Form::Entries => &[Form::Entries],
            Form::Members => &[Form::Members, Form::List],
            _ => &[Form::List, Form::Members, Form::Entries],
        };
        let label = forms.iter().copied().find(fits).and_then(Form::from_label);
        let Some(label) = label else {
            let form = written_form(value)?;
            return self.without_literal(form, &wanted).map(Suggestion::help);
        };
        let path = path_in(self.ctx, self.module_id, &wanted);
        let shown = path.clone().unwrap_or_else(|| self.ctx.display_ty(&wanted));
        let (given, ending) = if is_array {
            ("...", ")")
        } else {
            ("value.toArray()", ".toArray())")
        };
        let help = format!("write `{shown}.from({label}: {given})`");
        // `.toArray()` would bind to the last operand of `a + b`.
        let is_primary = is_array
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
