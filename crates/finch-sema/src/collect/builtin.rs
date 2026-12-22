//! Register a language or library callable once. A parameter owns its labels,
//! default, transfer rule and callback behavior. They stay together when a
//! declaration adds or reorders a parameter.

use super::{
    CallableKey, ConstValue, DefId, DefKind, ExitEffectSummary, ExitViolationKind,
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
    Primitive(&'static str),
    Requirement(WellKnown),
    StaticRequirement(WellKnown),
    DefaultMethod(WellKnown),
}

pub(super) struct Parameter {
    signature: ParamSig,
    usage: ParamSummary,
}

pub(super) fn arg(name: &str, ty: Ty) -> Parameter {
    Parameter {
        signature: ParamSig {
            ext_label: None,
            int_name: name.to_owned(),
            ty,
            is_sending: false,
            is_variadic: false,
            default_expr: None,
            default_const: None,
            span: Span::DUMMY,
        },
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

    pub(super) fn transfer(mut self) -> Self {
        self.signature.is_sending = true;
        self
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

/// A receiver's parameter that the checker binds before it uses a signature.
pub(super) fn placeholder(id: u32, name: &str) -> HirGenericParam {
    HirGenericParam {
        id: TypeParamId::new(id),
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
        placeholder(id.raw(), name)
    }

    pub(super) fn register_builtin(&mut self, owner: Owner, decl: Builtin<'_>) {
        use Owner::*;
        let def_id = decl.id;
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
            DefaultMethod(id) => (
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
        let key = CallableKey::new(
            decl.name,
            params.iter().map(|p| p.ext_label.clone()).collect(),
        );
        match owner {
            Free(_) | Private(_) => {
                if let Some(module) = self.modules.get_mut(&module_id) {
                    module.funcs.entry(key.clone()).or_default().push(def_id);
                    module
                        .funcs_by_base
                        .entry(decl.name.to_owned())
                        .or_default()
                        .push(def_id);
                }
            }
            Primitive(bucket) => self.builtin_methods.entry(bucket).or_default().push(def_id),
            Method(id) | Static(id) => self
                .inherent_methods
                .entry(id.def_id())
                .or_default()
                .push(def_id),
            Requirement(id) | StaticRequirement(id) | DefaultMethod(id) => {
                if let Some(t) = self.traits.get_mut(&id.def_id()) {
                    t.methods.push(def_id);
                }
            }
        }
        self.funcs.insert(
            def_id,
            FuncSig {
                def_id,
                module_id,
                package_id,
                kind,
                name: decl.name.to_owned(),
                callable_key: key,
                vis,
                is_test: false,
                is_static: matches!(owner, Static(_) | StaticRequirement(_)),
                owner_def,
                owner_ty: decl.receiver.or_else(|| is_trait.then_some(Ty::SelfTy)),
                trait_def: owner_def.filter(|_| is_trait),
                impl_id: None,
                generics: decl.generics,
                where_predicates: decl.predicates,
                params,
                ret_ty: decl.result,
                ret_sending: false,
                has_body: kind == FuncKind::TraitDefault,
                is_external_ffi: false,
                ffi_c_symbol: None,
                ffi_is_blocking: false,
                span: Span::DUMMY,
            },
        );
        // A trait method takes its effects from the selected witness, unless
        // its declaration states them.
        if !is_trait || decl.effects != ExitEffectSummary::default() {
            self.callback_summaries.insert(def_id, usage);
            self.exit_summaries.insert(def_id, decl.effects);
        }
    }
}
