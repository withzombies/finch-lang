//! Subscripts and literals of a type that gets them from a trait of the
//! library, see [`crate::language_forms`].
//!
//! `x[key]` becomes the same typed expression as for a native collection, so
//! an assignment can still see where it reads the old value. When the whole
//! function is checked, [`super::updating`] turns each into calls.

use super::making::is_made_empty;
use super::*;
use crate::ids::CallableKey;
use crate::language_forms::Form;
use crate::traits::match_conformance_head;

/// The method behind a form for one type.
pub(super) struct FormMethod {
    pub target: CallTarget,
    pub params: Vec<Ty>,
    pub ret: Ty,
}

/// What a call of `Lookup` gives for a key that is not there.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum KeyRead {
    Optional,
    OrDefault,
}

impl FnChecker<'_> {
    /// Whether a call is `get(_:)` of `Lookup`, or its `get(_:default:)` with
    /// the body from the trait.
    pub(super) fn reads_a_key(&self, target: &CallTarget) -> Option<KeyRead> {
        let (conformance, trait_def, method) = match target {
            CallTarget::TraitConformance {
                conformance,
                trait_def,
                method_def,
                ..
            } => (Some(*conformance), *trait_def, *method_def),
            CallTarget::GenericTrait {
                trait_def,
                method_def,
                ..
            } => (None, *trait_def, *method_def),
            _ => return None,
        };
        if self.ctx.form_trait(trait_def) != Some(Form::ReadKey.of()) {
            return None;
        }
        let key = &self.ctx.funcs.get(&method)?.callable_key;
        if *key == Form::ReadKey.method() {
            return Some(KeyRead::Optional);
        }
        let labels = vec![None, Some("default".to_string())];
        if *key != CallableKey::new(Form::ReadKey.method().base_name, labels) {
            return None;
        }
        let given = self
            .ctx
            .traits
            .get(&trait_def)?
            .methods
            .contains(self.ctx.conformance(conformance?)?.method_impls.get(key)?);
        given.then_some(KeyRead::OrDefault)
    }

    /// The method that `form` calls on a value of the normalized type `ty`.
    pub(super) fn form_method(&self, form: Form, ty: &Ty) -> Option<FormMethod> {
        let is_form = |of| self.ctx.form_trait(of) == Some(form.of());
        let (method, target) =
            self.trait_method_target(ty, &form.method(), form.is_static(), is_form)?;
        let sig = self.ctx.funcs.get(&method)?;
        let mut subst = HashMap::new();
        if let Some(owner) = &sig.owner_ty {
            self.unify_into_subst(owner, ty, &mut subst);
        }
        let resolve = |part: &Ty| {
            let part = part.substitute(&subst, Some(ty));
            self.where_env.normalize(self.ctx, &part)
        };
        Some(FormMethod {
            target,
            params: sig.params.iter().map(|p| resolve(&p.ty)).collect(),
            ret: resolve(&sig.ret_ty),
        })
    }

    /// The method `key` that a trait gives to the normalized type `ty`, and
    /// the target of a call that the source writes in another form. The
    /// methods behind such forms mention `Self` or an associated type, so a
    /// trait value has none.
    pub(super) fn trait_method_target(
        &self,
        ty: &Ty,
        key: &CallableKey,
        is_static: bool,
        is_trait: impl Fn(DefId) -> bool,
    ) -> Option<(DefId, CallTarget)> {
        if matches!(ty, Ty::Existential { .. } | Ty::Infer(_) | Ty::Error) {
            return None;
        }
        let accept = |sig: &FuncSig| (sig.callable_key == *key).then(Vec::new);
        let env = &self.where_env;
        let found = lookup_trait_method_on_ty(self.ctx, ty, &key.base_name, accept, env, is_static)
            .into_iter()
            .find(|found| is_trait(found.trait_def))?;
        let static_receiver = is_static.then(|| Box::new(ty.clone()));
        let target = match found.conformance {
            Some(conformance) => CallTarget::TraitConformance {
                conformance,
                trait_def: found.trait_def,
                method_def: found.method,
                static_receiver,
                type_args: vec![],
            },
            None => CallTarget::GenericTrait {
                trait_def: found.trait_def,
                method_def: found.method,
                static_receiver,
                type_args: vec![],
            },
        };
        Some((found.method, target))
    }

    /// Whether the brackets of `ty` read by key, and the method that does it.
    pub(super) fn subscript_method(&self, ty: &Ty) -> Option<(bool, FormMethod)> {
        let by_key = self.form_method(Form::ReadKey, ty).map(|m| (true, m));
        by_key.or_else(|| self.form_method(Form::ReadIndex, ty).map(|m| (false, m)))
    }

    pub(super) fn check_library_index(
        &mut self,
        receiver: HirExpr,
        ty: &Ty,
        index: &Expr,
        span: Span,
    ) -> HirExpr {
        let Some((is_dict, method)) = self.subscript_method(ty) else {
            let error = Diagnostic::error(format!(
                "type `{}` does not support subscript indexing",
                self.ctx.display_ty(ty)
            ))
            .with_code(codes::E0342)
            .with_primary_label(span, "cannot index this type")
            .with_hint(self.subscript_help(ty, "Lookup", "Indexed").as_deref());
            self.bag.emit(error);
            return HirExpr::error(span);
        };
        let index = self.check_subscript(index, method.params.first(), is_dict);
        self.has_library_subscripts = true;
        HirExpr {
            kind: HirExprKind::Index {
                receiver: Box::new(receiver),
                index: Box::new(index),
                is_dict,
            },
            ty: method.ret,
            span,
        }
    }

    fn check_subscript(&mut self, index: &Expr, wanted: Option<&Ty>, by_key: bool) -> HirExpr {
        let found = self.check_expr(index, wanted);
        if let Some(wanted) = wanted {
            let what = if by_key { "key" } else { "index" };
            self.check_assignable(wanted, &found.ty, index.span, what);
        }
        found
    }

    /// `x[k]` left of `=`.
    pub(super) fn check_library_target(
        &mut self,
        receiver: HirExpr,
        ty: &Ty,
        index: &Expr,
        span: Span,
    ) -> (HirAssignTarget, Ty) {
        let readable = self.subscript_method(ty).map(|(is_dict, _)| is_dict);
        let form = match readable {
            Some(false) => Form::ChangeIndex,
            _ => Form::ChangeKey,
        };
        let Some(method) = readable.and_then(|_| self.form_method(form, ty)) else {
            let name = self.ctx.display_ty(ty);
            let error = if readable.is_some() {
                Diagnostic::error(format!("the entries of `{name}` cannot be replaced"))
                    .with_primary_label(span, "this type is only read by key")
                    .with_help(
                        "it implements `Lookup`. `Keyed` adds `updating(_:_:)` and `removing(_:)`, and with them this assignment",
                    )
            } else {
                Diagnostic::error(format!(
                    "type `{name}` does not support subscript assignment"
                ))
                .with_primary_label(span, "cannot subscript-assign")
                .with_hint(self.subscript_help(ty, "Keyed", "Indexed").as_deref())
            };
            self.bag.emit(error.with_code(codes::E0342));
            return (HirAssignTarget::Wildcard, Ty::Error);
        };
        let is_dict = form == Form::ChangeKey;
        let index = self.check_subscript(index, method.params.first(), is_dict);
        self.has_library_subscripts = true;
        // The function that makes the new value returns it.
        let value = match method.params.into_iter().nth(1) {
            Some(Ty::Fn { ret, .. }) => *ret,
            _ => Ty::Error,
        };
        let target = HirAssignTarget::Index {
            receiver: Box::new(receiver),
            index: Box::new(index),
            is_dict,
        };
        (target, value)
    }

    /// How a type of a program gets brackets. A native type never does.
    fn subscript_help(&self, ty: &Ty, by_key: &str, by_index: &str) -> Option<String> {
        match ty {
            Ty::Param { name, .. } => Some(format!(
                "add `{by_key}` or `{by_index}` to the bounds of `{name}`"
            )),
            Ty::Struct { .. } | Ty::Class { .. } | Ty::Enum { .. } => Some(format!(
                "a type gets `x[key]` from the trait `{by_key}` and `x[index]` from `{by_index}`, both in `collections`"
            )),
            _ => None,
        }
    }

    /// A literal where the program names a type that makes itself from one.
    pub(super) fn library_literal(
        &mut self,
        expr: &Expr,
        expected: Option<&Ty>,
    ) -> Option<HirExpr> {
        let wanted = self.where_env.normalize(self.ctx, expected?);
        let form = literal_form(expr)?;
        let native = self.native_literal(form, &wanted)?;
        let literal = self.check_expr(expr, Some(&native));
        Some(self.make_from_literal(form, &wanted, literal))
    }

    /// The type of the native literal from which `wanted` can be made.
    fn native_literal(&self, form: Form, wanted: &Ty) -> Option<Ty> {
        if wanted.contains_infer() {
            return None;
        }
        match (form, wanted) {
            (Form::List, Ty::Set(item)) => Some(Ty::array((**item).clone())),
            (_, Ty::Array(_) | Ty::Dict(..) | Ty::Set(_)) => None,
            _ => native_type(
                form,
                self.form_method(form, wanted)?.params.into_iter().next()?,
            ),
        }
    }

    /// As [`Self::native_literal`] for the type of a parameter that still has
    /// unknown parts, such as `Ring<T>`. The call checks their bounds later.
    pub(super) fn literal_pattern(&self, expr: &Expr, parameter: &Ty) -> Option<(Form, Ty)> {
        let form = literal_form(expr)?;
        if let (Form::List, Ty::Set(item)) = (form, parameter) {
            return Some((form, Ty::array((**item).clone())));
        }
        parameter.nominal_def()?;
        let key = form.method();
        let found = self
            .ctx
            .form_traits
            .iter()
            .filter(|(_, of)| *of == form.of());
        let mut found = found.flat_map(|&(def, _)| self.ctx.conformances_for_trait(def));
        found.find_map(|&id| {
            let conformance = self.ctx.conformance(id)?;
            let subst = match_conformance_head(&conformance.target_ty, parameter)?;
            let method = conformance.method_impls.get(&key)?;
            let items = &self.ctx.funcs.get(method)?.params.first()?.ty;
            let items = items.substitute(&subst, Some(parameter));
            Some((form, native_type(form, items)?))
        })
    }

    /// `merging<S: Iterable>(_ other: S) where S.Item == (Key, Value)` says what a literal
    /// for `other` holds. So `[]` and `[:]` have a type there, as for a native parameter.
    pub(super) fn type_literal_sources<'b>(
        &self,
        sig: &FuncSig,
        inputs: impl Iterator<Item = (&'b CallArg, &'b Ty)>,
        subst: &mut HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
    ) {
        for (arg, parameter) in inputs {
            let (Ty::Param { id, .. }, Some(form)) = (parameter, literal_form(&arg.value)) else {
                continue;
            };
            if subst.contains_key(id) || sig.generics.iter().all(|g| g.id != *id) {
                continue;
            }
            for condition in &sig.where_predicates {
                let HirWherePredicate::Equal { lhs, rhs } = condition else {
                    continue;
                };
                // `S.Item`, which is resolved to `S.Iter.Item`.
                if !matches!(lhs, Ty::AssocProj { .. })
                    || lhs.find_component(|part| part == parameter).is_none()
                {
                    continue;
                }
                let known = |ty: &Ty, subst: &HashMap<TypeParamId, Ty>| {
                    let ty = ty.substitute(subst, self_ty);
                    self.where_env.normalize(self.ctx, &ty)
                };
                // Such a literal says what `T` is, and not the other way round.
                let open = |part: &Ty| matches!(part, Ty::Param { id, .. } if self.is_open(sig, *id, subst));
                if rhs.find_component(open).is_some() {
                    continue;
                }
                let item = known(rhs, subst);
                if item.contains_infer() || mentions_unbound_param(&item, &sig.generics) {
                    continue;
                }
                let Some(source) = native_type(form, Ty::array(item.clone())) else {
                    continue;
                };
                let mut chosen = subst.clone();
                chosen.insert(*id, source);
                if known(lhs, &chosen) == item {
                    *subst = chosen;
                    break;
                }
            }
        }
    }

    /// Call `from(items:)` or `from(entries:)` of `wanted` with a checked literal.
    pub(super) fn make_from_literal(&self, form: Form, wanted: &Ty, literal: HirExpr) -> HirExpr {
        let span = literal.span;
        if literal.ty.contains_error() {
            return HirExpr::error(span);
        }
        if let Ty::Set(item) = wanted {
            let from =
                CallTarget::direct(WellKnown::SetFromMethod.def_id(), vec![(**item).clone()]);
            return HirExpr::call(from, vec![literal], wanted.clone(), span);
        }
        let Some(method) = self.form_method(form, wanted) else {
            return literal;
        };
        if self.is_default
            && is_empty_literal(&literal)
            && let Ty::Struct { def, args } = &method.ret
            && is_made_empty(self.ctx, self.module_id, *def)
        {
            let target = CallTarget::StructInit {
                struct_def: *def,
                type_args: args.clone(),
                supplied_fields: Vec::new(),
            };
            return HirExpr::call(target, Vec::new(), method.ret, span);
        }
        let input = match (literal.kind, method.params.into_iter().next()) {
            (HirExprKind::DictLit(entries), Some(ty @ Ty::Array(_))) => {
                let Ty::Array(entry) = &ty else {
                    return HirExpr::error(span);
                };
                let entry = |(key, value): (HirExpr, HirExpr)| HirExpr {
                    span: key.span,
                    ty: (**entry).clone(),
                    kind: HirExprKind::Tuple(vec![key, value]),
                };
                HirExpr {
                    kind: HirExprKind::ArrayLit(entries.into_iter().map(entry).collect()),
                    ty,
                    span,
                }
            }
            (kind, _) => HirExpr {
                kind,
                ty: literal.ty,
                span,
            },
        };
        HirExpr::call(method.target, vec![input], method.ret, span)
    }
}

fn is_empty_literal(literal: &HirExpr) -> bool {
    match &literal.kind {
        HirExprKind::ArrayLit(items) => items.is_empty(),
        HirExprKind::DictLit(entries) => entries.is_empty(),
        _ => false,
    }
}

const fn literal_form(expr: &Expr) -> Option<Form> {
    match expr.kind {
        ExprKind::ArrayLit(_) => Some(Form::List),
        ExprKind::DictLit(_) => Some(Form::Entries),
        _ => None,
    }
}

/// `[(K, V)]`, which `from(entries:)` takes, stands in the program as `[K: V]`.
fn native_type(form: Form, input: Ty) -> Option<Ty> {
    if form == Form::List {
        return Some(input);
    }
    let Ty::Array(entry) = input else { return None };
    let Ty::Tuple(parts) = *entry else {
        return None;
    };
    let [key, value] = <[TupleFieldTy; 2]>::try_from(parts).ok()?;
    Some(Ty::dict(key.ty, value.ty))
}
