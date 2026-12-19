//! Register a language or library callable once. A parameter owns its labels,
//! default, transfer rule and callback behavior. They stay together when a
//! declaration adds or reorders a parameter.

use super::{
    CallableKey, ConstValue, DefKind, ExitEffectSummary, FuncKind, FuncSig, HirGenericParam,
    IntKind, MaxInvocations, ModuleId, PackageId, ParamSig, ParamSummary, SemaContext, Span, Ty,
    Vis, WellKnown,
};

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

    pub(super) fn at_most_once(mut self) -> Self {
        self.usage.max_invocations = MaxInvocations::ZeroOrOne;
        self
    }
}

pub(super) struct Builtin<'a> {
    id: WellKnown,
    name: &'a str,
    generics: Vec<HirGenericParam>,
    params: Vec<Parameter>,
    result: Ty,
    effects: ExitEffectSummary,
}

pub(super) fn signature(
    id: WellKnown,
    name: &str,
    params: Vec<Parameter>,
    result: Ty,
) -> Builtin<'_> {
    Builtin {
        id,
        name,
        generics: Vec::new(),
        params,
        result,
        effects: ExitEffectSummary::default(),
    }
}

impl Builtin<'_> {
    pub(super) fn generic(mut self, generics: Vec<HirGenericParam>) -> Self {
        self.generics = generics;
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
}

impl SemaContext {
    /// Allocate one identity for both the declaration and its uses.
    pub(super) fn type_parameter(
        &mut self,
        name: &str,
        bounds: Vec<super::DefId>,
    ) -> (HirGenericParam, Ty) {
        let id = self.alloc_type_param();
        (
            HirGenericParam {
                id,
                name: name.to_owned(),
                bounds,
            },
            Ty::Param {
                id,
                name: name.to_owned(),
            },
        )
    }

    pub(super) fn register_builtin(&mut self, owner: Owner, decl: Builtin<'_>) {
        use Owner::*;
        let def_id = decl.id.def_id();
        let (module_id, vis) = match owner {
            Free(module) => (module, Vis::Pub),
            Private(module) => (module, Vis::Private),
            _ => (ModuleId::PRELUDE, Vis::Pub),
        };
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
            PackageId::STD,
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
                package_id: PackageId::STD,
                kind,
                name: decl.name.to_owned(),
                callable_key: key,
                vis,
                is_test: false,
                is_static: matches!(owner, Static(_) | StaticRequirement(_)),
                owner_def,
                owner_ty: is_trait.then_some(Ty::SelfTy),
                trait_def: owner_def.filter(|_| is_trait),
                impl_id: None,
                generics: decl.generics,
                where_predicates: vec![],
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
        // A trait requirement takes its effects from the selected witness.
        if !is_trait {
            self.callback_summaries.insert(def_id, usage);
            self.exit_summaries.insert(def_id, decl.effects);
        }
    }
}
