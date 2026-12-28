//! The literals `[a, b]`, `[a: b]` and `#{a, b}`.
//!
//! Each makes a native collection, or a type that the program names and that
//! has the trait of the literal, see [`crate::language_forms`]. A set is made
//! from the array of its items, so no later stage knows a set literal.

use finch_diagnostics::{BytePos, TextEdit};

use super::making::is_made_empty;
use super::*;
use crate::language_forms::Form;
use crate::traits::match_conformance_head;

/// What stands between the brackets.
#[derive(Clone, Copy)]
pub(super) enum Items<'a> {
    Each(&'a [Expr]),
    Entries(&'a [(Expr, Expr)]),
}

impl Items<'_> {
    const fn is_empty(self) -> bool {
        match self {
            Self::Each(items) => items.is_empty(),
            Self::Entries(entries) => entries.is_empty(),
        }
    }
}

impl Form {
    /// The literal that has items too, in other brackets.
    const fn other_brackets(self) -> Option<Self> {
        match self {
            Self::List => Some(Self::Members),
            Self::Members => Some(Self::List),
            _ => None,
        }
    }

    const fn brackets(self) -> (&'static str, &'static str) {
        match self {
            Self::Members => ("#{", "}"),
            _ => ("[", "]"),
        }
    }
}

impl FnChecker<'_> {
    /// `expr` is a literal of this form with these items.
    pub(super) fn check_literal(
        &mut self,
        expr: &Expr,
        form: Form,
        items: Items<'_>,
        expected: Option<&Ty>,
    ) -> HirExpr {
        if let Some(value) = self.library_literal(expr, form, expected) {
            return value;
        }
        let span = expr.span;
        let native = expected.filter(|ty| Form::native(ty) == Some(form));
        if items.is_empty() && native.is_none() {
            return self.empty_literal(form, expected, span);
        }
        match items {
            Items::Each(items) => {
                let mut item_ty = native.and_then(item_of).cloned();
                let context = if form == Form::Members {
                    "set element"
                } else {
                    "array element"
                };
                let mut checked = Vec::with_capacity(items.len());
                for item in items {
                    let item =
                        self.check_literal_item(item, &mut item_ty, checked.iter_mut(), context);
                    checked.push(item);
                }
                let array = HirExpr {
                    kind: HirExprKind::ArrayLit(checked),
                    ty: Ty::array(item_ty.unwrap_or(Ty::Error)),
                    span,
                };
                if form == Form::Members {
                    set_of(array)
                } else {
                    array
                }
            }
            Items::Entries(entries) => {
                let (mut key_ty, mut value_ty) = match native {
                    Some(Ty::Dict(key, value)) => (Some((**key).clone()), Some((**value).clone())),
                    _ => (None, None),
                };
                let mut checked = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    let key = self.check_literal_item(
                        key,
                        &mut key_ty,
                        checked.iter_mut().map(|(key, _)| key),
                        "dictionary key",
                    );
                    let value = self.check_literal_item(
                        value,
                        &mut value_ty,
                        checked.iter_mut().map(|(_, value)| value),
                        "dictionary value",
                    );
                    checked.push((key, value));
                }
                HirExpr {
                    kind: HirExprKind::DictLit(checked),
                    ty: Ty::dict(key_ty.unwrap_or(Ty::Error), value_ty.unwrap_or(Ty::Error)),
                    span,
                }
            }
        }
    }

    /// The same items in the brackets that `wanted` needs.
    pub(super) fn rebracketed(&self, wanted: &Ty, value: &HirExpr) -> Option<Suggestion> {
        let (form, items) = literal_items(value)?;
        let other = form.other_brackets()?;
        let (inner, is_optional) = match wanted {
            Ty::Optional(payload) => (payload.as_ref(), true),
            _ => (wanted, false),
        };
        if !self.takes_literal(other, inner) {
            return None;
        }
        let (open, close) = other.brackets();
        let shown = format!("{open}{}{close}", shown_items(items));
        if is_optional {
            return Some(Suggestion::help(format!("write `.some({shown})`")));
        }
        let span = value.span;
        let (given, _) = form.brackets();
        let edit = |start: u32, end: u32, text: &str| TextEdit {
            span: Span::new(span.file, BytePos(start), BytePos(end)),
            text: text.to_string(),
        };
        let first = span.start.0;
        let last = span.end.0;
        Some(Suggestion::safe_fix(
            format!("write `{shown}`. `finch lint --fix` can do it"),
            vec![
                edit(first, first.saturating_add(given.len() as u32), open),
                edit(last.saturating_sub(1), last, close),
            ],
        ))
    }

    /// Whether a literal of this form makes a `wanted`.
    pub(super) fn takes_literal(&self, form: Form, wanted: &Ty) -> bool {
        match Form::native(wanted) {
            Some(native) => native == form || is_set_in_brackets(form, wanted),
            None => self.form_method(form, wanted).is_some(),
        }
    }

    /// A literal where the program names a type that makes itself from one.
    fn library_literal(
        &mut self,
        expr: &Expr,
        form: Form,
        expected: Option<&Ty>,
    ) -> Option<HirExpr> {
        let wanted = self.where_env.normalize(self.ctx, expected?);
        let native = self.native_literal(form, &wanted)?;
        let literal = self.check_expr(expr, Some(&native));
        Some(self.make_from_literal(form, &wanted, literal))
    }

    /// The type of the native literal from which `wanted` can be made.
    fn native_literal(&self, form: Form, wanted: &Ty) -> Option<Ty> {
        if wanted.contains_infer() || Form::native(wanted) == Some(form) {
            return None;
        }
        if is_set_in_brackets(form, wanted) {
            return item_of(wanted).cloned().map(Ty::array);
        }
        let input = self.form_method(form, wanted)?.params.into_iter().next()?;
        native_type(form, input)
    }

    /// As [`Self::native_literal`] for the type of a parameter that still has
    /// unknown parts, such as `Ring<T>`. The call checks their bounds later.
    pub(super) fn literal_pattern(&self, expr: &Expr, parameter: &Ty) -> Option<(Form, Ty)> {
        let form = literal_form(expr)?;
        if is_set_in_brackets(form, parameter) {
            return Some((form, Ty::array(item_of(parameter)?.clone())));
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

    /// Call `from(items:)`, `from(entries:)` or `from(members:)` of `wanted` with a
    /// checked literal, or with an array of the items.
    pub(super) fn make_from_literal(
        &mut self,
        form: Form,
        wanted: &Ty,
        literal: HirExpr,
    ) -> HirExpr {
        let span = literal.span;
        if literal.ty.contains_error() {
            return HirExpr::error(span);
        }
        if is_set_in_brackets(form, wanted) {
            return set_of(literal);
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
                // An array boxes a value of a trait type itself, and a tuple does not.
                let (key_ty, value_ty) = match entry.as_ref() {
                    Ty::Tuple(parts) => match parts.as_slice() {
                        [key, value] => (key.ty.clone(), value.ty.clone()),
                        _ => return HirExpr::error(span),
                    },
                    _ => return HirExpr::error(span),
                };
                let mut items = Vec::with_capacity(entries.len());
                for (key, value) in entries {
                    let at = key.span;
                    let key = self.convert(key, Some(&key_ty));
                    let value = self.convert(value, Some(&value_ty));
                    items.push(HirExpr {
                        kind: HirExprKind::Tuple(vec![key, value]),
                        ty: (**entry).clone(),
                        span: at,
                    });
                }
                HirExpr {
                    kind: HirExprKind::ArrayLit(items),
                    ty,
                    span,
                }
            }
            // The array that the native set would be made from.
            (HirExprKind::Call { mut args, .. }, Some(ty)) if matches!(literal.ty, Ty::Set(_)) => {
                args.pop().unwrap_or(HirExpr {
                    kind: HirExprKind::ArrayLit(vec![]),
                    ty,
                    span,
                })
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

/// `[1, 2]` where a `Set` is expected. The compiler makes it without the
/// trait, so it works in a program that does not load `collections`.
const fn is_set_in_brackets(form: Form, wanted: &Ty) -> bool {
    matches!((form, wanted), (Form::List, Ty::Set(_)))
}

/// The set with the items of `array`.
pub(super) fn set_of(array: HirExpr) -> HirExpr {
    let span = array.span;
    let Some(item) = item_of(&array.ty).cloned() else {
        return HirExpr::error(span);
    };
    if is_empty_literal(&array) {
        return HirExpr::empty_set(item, span);
    }
    let ty = Ty::set(item.clone());
    let from = CallTarget::direct(WellKnown::SetFromMethod.def_id(), vec![item]);
    HirExpr::call(from, vec![array], ty, span)
}

fn is_empty_literal(literal: &HirExpr) -> bool {
    match &literal.kind {
        HirExprKind::ArrayLit(items) => items.is_empty(),
        HirExprKind::DictLit(entries) => entries.is_empty(),
        HirExprKind::Call { target, .. } => {
            target.callee_def() == Some(WellKnown::SetCtor.def_id())
        }
        _ => false,
    }
}

/// The items of an array or set literal. `Set.from([1])` has another span than
/// its array and is no literal.
fn literal_items(value: &HirExpr) -> Option<(Form, &[HirExpr])> {
    match &value.kind {
        HirExprKind::ArrayLit(items) => Some((Form::List, items)),
        HirExprKind::Call { target, args, .. }
            if target.callee_def() == Some(WellKnown::SetFromMethod.def_id()) =>
        {
            match args.as_slice() {
                [array] if array.span == value.span => match &array.kind {
                    HirExprKind::ArrayLit(items) => Some((Form::Members, items)),
                    _ => None,
                },
                _ => None,
            }
        }
        _ => None,
    }
}

/// The form of a literal in the source.
pub(super) fn written_form(value: &HirExpr) -> Option<Form> {
    match &value.kind {
        HirExprKind::DictLit(_) => Some(Form::Entries),
        _ => literal_items(value).map(|(form, _)| form),
    }
}

/// `1, 2` for a help, or `...` for items that take more than a few words.
fn shown_items(items: &[HirExpr]) -> String {
    let shown = |item: &HirExpr| match &item.kind {
        HirExprKind::IntLit { value, .. } => Some(value.to_string()),
        HirExprKind::BoolLit(value) => Some(value.to_string()),
        HirExprKind::StringLit(text) if text.len() <= 20 => Some(format!("{text:?}")),
        _ => None,
    };
    let all: Option<Vec<_>> = items.iter().map(shown).collect();
    all.filter(|all| all.len() <= 4)
        .map_or_else(|| "...".to_string(), |all| all.join(", "))
}

const fn item_of(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::Array(item) | Ty::Set(item) => Some(item),
        _ => None,
    }
}

const fn literal_form(expr: &Expr) -> Option<Form> {
    match expr.kind {
        ExprKind::ArrayLit(_) => Some(Form::List),
        ExprKind::DictLit(_) => Some(Form::Entries),
        ExprKind::SetLit(_) => Some(Form::Members),
        _ => None,
    }
}

/// `[(K, V)]`, which `from(entries:)` takes, stands in the program as `[K: V]`,
/// and `[T]` for `from(members:)` as a `Set<T>`.
fn native_type(form: Form, input: Ty) -> Option<Ty> {
    if form == Form::List {
        return Some(input);
    }
    let Ty::Array(entry) = input else { return None };
    if form == Form::Members {
        return Some(Ty::Set(entry));
    }
    let Ty::Tuple(parts) = *entry else {
        return None;
    };
    let [key, value] = <[TupleFieldTy; 2]>::try_from(parts).ok()?;
    Some(Ty::dict(key.ty, value.ty))
}
