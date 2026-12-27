//! Register a language or library callable once. A parameter owns its labels,
//! default, transfer rule and callback behavior. They stay together when a
//! declaration adds or reorders a parameter.

use super::{
    BuiltinOwner, ConstValue, DefId, DefKind, ExitEffectSummary, ExitViolationKind,
    ExitViolationReason, FuncKind, FuncSig, HirGenericParam, HirWherePredicate, IntKind,
    MaxInvocations, ModuleId, PackageId, ParamSig, ParamSummary, SemaContext, Span, Ty,
    TypeParamId, Vis, WellKnown,
};

/// Registers callables of one owner. A row reads like a declaration, and
/// names its generics, bounds and effects by calling methods of [`Builtin`]:
/// `ArrayGetMethod "get"(arg("index", Ty::int())) -> Ty::optional(item.ty());`
macro_rules! declare {
    ($ctx:ident, $owner:expr; $(
        $id:ident $name:literal ($($param:expr),* $(,)?) -> $result:expr
        $(, $call:ident($($value:expr),* $(,)?))*;
    )*) => {$(
        $ctx.register_builtin(
            $owner,
            signature(WellKnown::$id.def_id(), $name, vec![$($param),*], $result)
                $(.$call($($value),*))*,
        );
    )*};
}
pub(super) use declare;

#[derive(Clone, Copy)]
pub(super) enum Owner {
    Free(ModuleId),
    Private(ModuleId),
    Method(WellKnown),
    Static(WellKnown),
    Primitive(BuiltinOwner),
    StaticPrimitive(BuiltinOwner),
    Requirement(WellKnown),
    StaticRequirement(WellKnown),
    DefaultMethod(WellKnown),
    StaticDefaultMethod(WellKnown),
}

pub(super) struct Parameter {
    signature: ParamSig,
    usage: ParamSummary,
}

pub(super) fn arg(name: &str, ty: Ty) -> Parameter {
    Parameter {
        signature: ParamSig::new(None, name.to_owned(), ty, Span::DUMMY),
        usage: ParamSummary::default(),
    }
}

pub(super) fn labeled(label: &str, name: &str, ty: Ty) -> Parameter {
    let mut p = arg(name, ty);
    p.signature.ext_label = Some(label.to_owned());
    p
}

pub(super) fn named(name: &str, ty: Ty) -> Parameter {
    labeled(name, name, ty)
}

impl Parameter {
    pub(super) fn default(mut self, value: Option<ConstValue>) -> Self {
        self.signature.default_const = value;
        self
    }

    pub(super) fn default_int(self, value: i128) -> Self {
        self.default(Some(ConstValue::Int {
            kind: IntKind::Int,
            value,
        }))
    }

    pub(super) fn usage(mut self, usage: ParamSummary) -> Self {
        self.usage = usage;
        self
    }

    /// The callback can outlive the call.
    pub(super) fn retained(mut self) -> Self {
        self.usage.escapes = true;
        self
    }

    /// The callback runs on another task, for the reason in `trace`.
    pub(super) fn on_child_task(mut self, trace: &str) -> Self {
        self.usage.crosses_task = true;
        self.usage.trace.push(trace.to_owned());
        self
    }

    pub(super) fn at_most_once(mut self) -> Self {
        self.usage.max_invocations = MaxInvocations::ZeroOrOne;
        self
    }
}

pub(super) struct Builtin<'a> {
    id: DefId,
    name: &'a str,
    generics: Vec<HirGenericParam>,
    predicates: Vec<HirWherePredicate>,
    receiver: Option<Ty>,
    params: Vec<Parameter>,
    result: Ty,
    effects: ExitEffectSummary,
    stays: Vec<Ty>,
}

pub(super) fn signature(id: DefId, name: &str, params: Vec<Parameter>, result: Ty) -> Builtin<'_> {
    Builtin {
        id,
        name,
        generics: Vec::new(),
        predicates: Vec::new(),
        receiver: None,
        params,
        result,
        effects: ExitEffectSummary::default(),
        stays: Vec::new(),
    }
}

impl Builtin<'_> {
    pub(super) fn generic(mut self, generics: impl Into<Vec<HirGenericParam>>) -> Self {
        self.generics = generics.into();
        self
    }

    /// `where ty: bound`
    pub(super) fn bound(mut self, ty: Ty, bound: WellKnown) -> Self {
        self.predicates.push(HirWherePredicate::Bound {
            ty,
            trait_def: bound.def_id(),
        });
        self
    }

    /// Values of these types never reach another task, for the reason given.
    /// A declaration that starts a task needs this or `Send` for each of its
    /// type parameters. See [`Self::unchecked_crossing`].
    pub(super) fn stays<const N: usize>(mut self, types: [Ty; N], _reason: &str) -> Self {
        self.stays.extend(types);
        self
    }

    /// A type whose values this declaration may give to another task although
    /// nothing requires `Send`. The other task could then change an object
    /// while the caller uses it.
    fn unchecked_crossing(&self) -> Option<Ty> {
        let starts_task =
            self.effects.can_spawn || self.params.iter().any(|p| p.usage.crosses_task);
        if !starts_task {
            return None;
        }
        let send = WellKnown::Send.def_id();
        let bounded = |ty: &Ty| {
            self.stays.contains(ty)
                || self
                    .generics
                    .iter()
                    .any(|p| p.ty() == *ty && p.bounds.contains(&send))
                || self.predicates.iter().any(|p| {
                    matches!(p, HirWherePredicate::Bound { ty: bound, trait_def }
                        if bound == ty && *trait_def == send)
                })
        };
        let checked = |ty: &Ty| {
            bounded(ty)
                || self.predicates.iter().any(|p| {
                    matches!(p, HirWherePredicate::Equal { lhs, rhs }
                        if (lhs == ty && bounded(rhs)) || (rhs == ty && bounded(lhs)))
                })
        };
        let mut open = Vec::new();
        let types = self.params.iter().map(|p| &p.signature.ty);
        for ty in types.chain([&self.result]).chain(&self.receiver) {
            element_types(ty, &mut open);
        }
        open.into_iter().find(|ty| !checked(ty))
    }

    /// `where lhs == rhs`
    pub(super) fn equal(mut self, lhs: Ty, rhs: Ty) -> Self {
        self.predicates.push(HirWherePredicate::Equal { lhs, rhs });
        self
    }

    /// Available only on receivers of this type.
    pub(super) fn receiver(mut self, ty: Ty) -> Self {
        self.receiver = Some(ty);
        self
    }

    pub(super) fn exit_safe(mut self) -> Self {
        self.effects.audited_safe = true;
        self
    }

    pub(super) fn effects(mut self, effects: ExitEffectSummary) -> Self {
        self.effects = effects;
        self
    }

    /// Calling `callee` can suspend the task, as `detail` tells the user.
    pub(super) fn parks(self, callee: &str, detail: &str) -> Self {
        self.effect(ExitViolationKind::Parks, callee, detail)
            .also_parks()
    }

    /// Calling `callee` can start a child task, as `detail` tells the user.
    pub(super) fn spawns(self, callee: &str, detail: &str) -> Self {
        self.effect(ExitViolationKind::SpawnsChild, callee, detail)
            .also_spawns()
    }

    /// Can suspend too, but another effect explains the violation.
    pub(super) fn also_parks(mut self) -> Self {
        self.effects.can_park = true;
        self
    }

    /// Can start a task too, but another effect explains the violation.
    pub(super) fn also_spawns(mut self) -> Self {
        self.effects.can_spawn = true;
        self
    }

    fn effect(mut self, kind: ExitViolationKind, callee: &str, detail: &str) -> Self {
        self.effects.reasons.push(ExitViolationReason {
            kind,
            detail: detail.to_owned(),
            call_chain: vec![callee.to_owned()],
        });
        self
    }
}

/// The generic types that `ty` names. An associated type counts as a whole.
fn element_types(ty: &Ty, found: &mut Vec<Ty>) {
    match ty {
        Ty::Param { .. } | Ty::AssocProj { .. } => found.push(ty.clone()),
        _ => {
            ty.all_parts(ty, &mut |part, _| {
                element_types(part, found);
                true
            });
        }
    }
}

/// `(params) -> ret`
pub(super) fn func<const N: usize>(params: [Ty; N], ret: Ty) -> Ty {
    Ty::func(params.into(), ret)
}

/// An opaque runtime type, `id<args>`.
pub(super) fn handle<const N: usize>(id: WellKnown, args: [Ty; N]) -> Ty {
    Ty::well_known_opaque(id, args.into())
}

pub(super) fn stream(item: Ty) -> Ty {
    handle(WellKnown::Stream, [item])
}

pub(super) fn scope() -> Ty {
    handle(WellKnown::Scope, [])
}

/// `time.Duration`. Native calls receive its milliseconds.
pub(super) fn duration() -> Ty {
    Ty::Struct {
        def: WellKnown::Duration.def_id(),
        args: Vec::new(),
    }
}

/// A standard enum without generic arguments, usually an error type.
pub(super) fn plain_enum(id: WellKnown) -> Ty {
    Ty::well_known_enum(id, Vec::new())
}

/// `Result<ok, IOError>`
pub(super) fn io_result(ok: Ty) -> Ty {
    Ty::result(ok, plain_enum(WellKnown::IOError))
}

/// `base.name`, an associated type of `trait_id`.
pub(super) fn projection(base: Ty, trait_id: WellKnown, name: &str) -> Ty {
    Ty::AssocProj {
        base: Box::new(base),
        trait_def: trait_id.def_id(),
        assoc_name: name.to_owned(),
    }
}

/// The element of an array or a set, and the key of a dictionary, in the
/// signatures of their methods. Allocated parameters start at 1.
pub(crate) const ELEMENT_PARAM: TypeParamId = TypeParamId::new(0);
/// The value of a dictionary in the signatures of its methods.
pub(crate) const VALUE_PARAM: TypeParamId = TypeParamId::new(u32::MAX - 1);

/// A receiver's parameter that the checker binds before it uses a signature.
pub(super) fn placeholder(id: TypeParamId, name: &str) -> HirGenericParam {
    HirGenericParam {
        id,
        name: name.to_owned(),
        bounds: Vec::new(),
    }
}

impl SemaContext {
    /// Allocate one identity for both the declaration and its uses.
    pub(super) fn type_parameter(&mut self, name: &str, bounds: &[WellKnown]) -> HirGenericParam {
        HirGenericParam {
            id: self.alloc_type_param(),
            name: name.to_owned(),
            bounds: bounds.iter().map(|bound| bound.def_id()).collect(),
        }
    }

    /// The parameter of a generic opaque type, under its documented name.
    pub(super) fn opaque_parameter(&self, owner: WellKnown, name: &str) -> HirGenericParam {
        let id = self.opaques[&owner.def_id()].generics[0].id;
        placeholder(id, name)
    }

    pub(super) fn register_builtin(&mut self, owner: Owner, decl: Builtin<'_>) {
        use Owner::*;
        let def_id = decl.id;
        debug_assert_eq!(
            decl.unchecked_crossing(),
            None,
            "`{}` starts a task: require `Send`, or say with `stays` why the value stays here",
            decl.name
        );
        let (module_id, vis) = match owner {
            Free(module) => (module, Vis::Pub),
            Private(module) => (module, Vis::Private),
            _ => (ModuleId::PRELUDE, Vis::Pub),
        };
        let package_id = self
            .modules
            .get(&module_id)
            .map_or(PackageId::STD, |module| module.package_id);
        let (kind, definition, owner_def) = match owner {
            Free(_) | Private(_) => (FuncKind::Free, DefKind::FreeFunc, None),
            Primitive(_) => (FuncKind::InherentMethod, DefKind::InherentMethod, None),
            StaticPrimitive(_) => (FuncKind::StaticMethod, DefKind::StaticMethod, None),
            Method(id) => (
                FuncKind::InherentMethod,
                DefKind::InherentMethod,
                Some(id.def_id()),
            ),
            Static(id) => (
                FuncKind::StaticMethod,
                DefKind::StaticMethod,
                Some(id.def_id()),
            ),
            Requirement(id) | StaticRequirement(id) => (
                FuncKind::TraitRequirement,
                DefKind::TraitMethod,
                Some(id.def_id()),
            ),
            DefaultMethod(id) | StaticDefaultMethod(id) => (
                FuncKind::TraitDefault,
                DefKind::TraitMethod,
                Some(id.def_id()),
            ),
        };
        let is_trait = definition == DefKind::TraitMethod;
        self.register_def(
            def_id,
            module_id,
            package_id,
            decl.name,
            vis,
            definition,
            Span::DUMMY,
        );
        let (params, usage): (Vec<_>, Vec<_>) = decl
            .params
            .into_iter()
            .map(|p| (p.signature, p.usage))
            .unzip();
        let sig = FuncSig {
            vis,
            is_static: matches!(
                owner,
                Static(_) | StaticPrimitive(_) | StaticRequirement(_) | StaticDefaultMethod(_)
            ),
            owner_def,
            owner_ty: decl.receiver.or_else(|| is_trait.then_some(Ty::SelfTy)),
            trait_def: owner_def.filter(|_| is_trait),
            generics: decl.generics,
            where_predicates: decl.predicates,
            has_body: kind == FuncKind::TraitDefault,
            ..FuncSig::new(
                def_id,
                (module_id, package_id),
                kind,
                decl.name,
                params,
                decl.result,
                Span::DUMMY,
            )
        };
        match owner {
            Free(_) | Private(_) => {
                if let Some(module) = self.modules.get_mut(&module_id) {
                    module
                        .funcs
                        .entry(sig.callable_key.clone())
                        .or_default()
                        .push(def_id);
                    module
                        .funcs_by_base
                        .entry(decl.name.to_owned())
                        .or_default()
                        .push(def_id);
                }
            }
            Primitive(bucket) | StaticPrimitive(bucket) => {
                self.builtin_methods.entry(bucket).or_default().push(def_id);
            }
            Method(id) | Static(id) => self
                .inherent_methods
                .entry(id.def_id())
                .or_default()
                .push(def_id),
            Requirement(id)
            | StaticRequirement(id)
            | DefaultMethod(id)
            | StaticDefaultMethod(id) => {
                if let Some(t) = self.traits.get_mut(&id.def_id()) {
                    t.methods.push(def_id);
                }
            }
        }
        self.funcs.insert(def_id, sig);
        // A trait method takes its effects from the selected witness, unless
        // its declaration states them.
        if !is_trait || decl.effects != ExitEffectSummary::default() {
            self.callback_summaries.insert(def_id, usage);
            self.exit_summaries.insert(def_id, decl.effects);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn starts_task(item: &HirGenericParam) -> Builtin<'static> {
        signature(
            WellKnown::StreamBufferMethod.def_id(),
            "buffer",
            vec![arg("capacity", Ty::int())],
            stream(Ty::array(item.ty())),
        )
        .spawns("Stream", "starts a producer")
    }

    #[test]
    fn a_declaration_that_starts_a_task_states_what_may_cross() {
        let item = placeholder(ELEMENT_PARAM, "T");
        assert_eq!(starts_task(&item).unchecked_crossing(), Some(item.ty()));
        let bounded = starts_task(&item).bound(item.ty(), WellKnown::Send);
        assert_eq!(bounded.unchecked_crossing(), None);
        let kept = starts_task(&item).stays([item.ty()], "the caller keeps it");
        assert_eq!(kept.unchecked_crossing(), None);
        let other = starts_task(&item).bound(item.ty(), WellKnown::Hashable);
        assert_eq!(other.unchecked_crossing(), Some(item.ty()));
    }

    #[test]
    fn a_callback_on_a_child_task_counts_even_without_a_spawn_effect() {
        let item = placeholder(ELEMENT_PARAM, "T");
        let call = |work: Parameter| {
            signature(
                WellKnown::ServiceCallMethod.def_id(),
                "call",
                vec![work],
                Ty::Void,
            )
        };
        let work = || arg("work", func([item.ty()], Ty::Void));
        assert_eq!(call(work()).unchecked_crossing(), None);
        assert_eq!(
            call(work().on_child_task("runs elsewhere")).unchecked_crossing(),
            Some(item.ty())
        );
    }

    #[test]
    fn an_associated_type_needs_its_own_bound_or_an_equal_type_with_one() {
        let [a, b] = [
            placeholder(ELEMENT_PARAM, "A"),
            placeholder(TypeParamId::new(1), "B"),
        ];
        let item = |p: &HirGenericParam| projection(p.ty(), WellKnown::Cursor, "Item");
        let merge = || {
            signature(
                WellKnown::StreamsMerge.def_id(),
                "merge",
                vec![arg("first", item(&a)), arg("second", item(&b))],
                Ty::Void,
            )
            .spawns("streams.merge", "starts producers")
        };
        let one = || merge().bound(item(&a), WellKnown::Send);
        assert_eq!(merge().unchecked_crossing(), Some(item(&a)));
        assert_eq!(one().unchecked_crossing(), Some(item(&b)));
        assert_eq!(one().equal(item(&a), item(&b)).unchecked_crossing(), None);
    }
}
