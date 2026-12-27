//! Compares the methods of an `impl` with those that its trait declares.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag};

use super::{builtin_iterable_item, is_iter_projection, satisfies_trait};
use crate::assoc::WhereEnv;
use crate::collect::{FuncSig, ImplInfo, SemaContext, TraitInfo};
use crate::hir::{HirConformance, HirGenericParam, HirWherePredicate};
use crate::ids::{CallableKey, DefId, TypeParamId};
use crate::infer::properties::own_property;
use crate::ty::Ty;

/// Selects a method or a default for each requirement of the trait. Every
/// conformance and its associated types must be known.
pub(super) fn check_methods(
    ctx: &SemaContext,
    imp: &ImplInfo,
    conf: &HirConformance,
    bag: &mut DiagnosticBag,
) -> BTreeMap<CallableKey, DefId> {
    let mut selected = BTreeMap::new();
    let Some(info) = ctx.traits.get(&conf.trait_def) else {
        return selected;
    };
    let mut written: HashMap<&CallableKey, &FuncSig> = HashMap::new();
    for method in &imp.methods {
        let sig = &ctx.funcs[method];
        if written.insert(&sig.callable_key, sig).is_some() {
            bag.emit(
                Diagnostic::error(format!(
                    "duplicate method `{}` in `impl {} for {}`",
                    sig.callable_key,
                    info.name,
                    ctx.display_ty(&imp.target_ty)
                ))
                .with_code("E0268")
                .with_primary_label(sig.span, "duplicate method implementation"),
            );
        }
    }
    let requirements = info.methods.iter().map(|id| &ctx.funcs[id]);
    // Contradictions are reported where the conditions are written.
    let known = |generics: &[_], predicates: &[_]| {
        let mut reported = DiagnosticBag::new();
        WhereEnv::build(ctx, generics, predicates, imp.span, &mut reported)
    };
    let outer = known(&conf.generics, &conf.where_predicates);

    for req in requirements.clone() {
        let Some(&method) = written.get(&req.callable_key) else {
            if let Some(method) = written.get(&twin(&req.callable_key)) {
                bag.emit(kind_mismatch(info, req, method));
            } else if req.has_body {
                selected.insert(req.callable_key.clone(), req.def_id);
            } else {
                // `impl Debug for AccessToken {}` ends here.
                bag.emit(missing_method(ctx, imp, info, req));
            }
            continue;
        };
        selected.insert(req.callable_key.clone(), method.def_id);
        if req.is_static != method.is_static {
            bag.emit(static_mismatch(req, method));
        }
        if req.generics.len() != method.generics.len() {
            bag.emit(
                Diagnostic::error(format!(
                    "method `{}` has {} generic parameter(s), but trait `{}` requires {}",
                    method.callable_key,
                    method.generics.len(),
                    info.name,
                    req.generics.len()
                ))
                .with_code("E0270")
                .with_primary_label(method.span, "generic parameter count mismatch"),
            );
            continue;
        }
        let promised;
        let env = if method.generics.is_empty()
            && method.where_predicates.is_empty()
            && req.where_predicates.is_empty()
        {
            &outer
        } else {
            let (generics, predicates) = promises(ctx, conf, &outer, req, method);
            promised = known(&generics, &predicates);
            &promised
        };
        let check = MethodCheck {
            ctx,
            conf,
            info,
            env,
            outer: &outer,
            req,
            method,
        };
        check.signature(bag);
        check.conditions(bag);
    }

    for method in &imp.methods {
        let sig = &ctx.funcs[method];
        let twin = twin(&sig.callable_key);
        if !requirements
            .clone()
            .any(|req| req.callable_key == sig.callable_key || req.callable_key == twin)
        {
            bag.emit(
                Diagnostic::error(format!(
                    "{} `{}` is not a member of trait `{}`{}",
                    kind_of(sig),
                    sig.callable_key,
                    info.name,
                    if info.supertraits.is_empty() {
                        ""
                    } else {
                        " or of its supertraits"
                    }
                ))
                .with_code("E0275")
                .with_primary_label(sig.span, "not declared in trait"),
            );
        }
    }
    selected
}

/// The property of the same name as a method without parameters, and the other
/// way around.
fn twin(key: &CallableKey) -> CallableKey {
    CallableKey {
        is_property: !key.is_property,
        ..key.clone()
    }
}

fn kind_of(sig: &FuncSig) -> &'static str {
    if sig.callable_key.is_property {
        "property"
    } else {
        "method"
    }
}

fn kind_mismatch(info: &TraitInfo, req: &FuncSig, method: &FuncSig) -> Diagnostic {
    let name = &req.name;
    let form = if req.callable_key.is_property {
        format!("write `var {name}: ... {{ ... }}`")
    } else {
        format!("write `func {name}() -> ... {{ ... }}`")
    };
    Diagnostic::error(format!(
        "`{name}` is a {} of trait `{}`, and this is a {}",
        kind_of(req),
        info.name,
        kind_of(method)
    ))
    .with_code("E0275")
    .with_primary_label(method.span, form)
    .with_secondary_label(req.span, "the trait declares it here")
}

fn missing_method(
    ctx: &SemaContext,
    imp: &ImplInfo,
    info: &TraitInfo,
    req: &FuncSig,
) -> Diagnostic {
    let target = ctx.display_ty(&imp.target_ty);
    let help = if req.callable_key.is_property {
        let name = &req.name;
        let ty = ctx.display_ty(&req.ret_ty.substitute(&HashMap::new(), Some(&imp.target_ty)));
        let private = own_property(ctx, &imp.target_ty, name).is_some();
        if private {
            format!(
                "make `{name}` of `{target}` public, or write `var {name}: {ty} {{ ... }}` here"
            )
        } else {
            format!(
                "give `{target}` a property `{name}`, or write `var {name}: {ty} {{ ... }}` here"
            )
        }
    } else {
        "implement the missing method, or request compiler synthesis on the type declaration"
            .to_owned()
    };
    Diagnostic::error(format!(
        "missing required {} `{}` in `impl {} for {target}`",
        kind_of(req),
        req.callable_key,
        info.name,
    ))
    .with_code("E0274")
    .with_primary_label(
        imp.span,
        format!("missing implementation of `{}`", req.callable_key),
    )
    .with_help(help)
}

fn static_mismatch(req: &FuncSig, method: &FuncSig) -> Diagnostic {
    let key = &req.callable_key;
    let message = if req.is_static {
        format!("trait requirement `{key}` is `static`, but implementation omits `static`")
    } else {
        format!(
            "trait requirement `{key}` is an instance method, but implementation is marked `static`"
        )
    };
    Diagnostic::error(message)
        .with_code("E0269")
        .with_primary_label(method.span, "mismatched `static` modifier")
        .with_secondary_label(req.span, "trait requirement declared here")
}

/// The type parameters of a requirement, in the names of the implementing method.
pub(crate) fn renamed(req: &FuncSig, method: &FuncSig) -> HashMap<TypeParamId, Ty> {
    let names = req.generics.iter().zip(&method.generics);
    names.map(|(r, m)| (r.id, m.ty())).collect()
}

/// What a caller that knows only the trait has checked, in the names of the
/// implementation: its own conditions and those of the requirement.
fn promises(
    ctx: &SemaContext,
    conf: &HirConformance,
    outer: &WhereEnv,
    req: &FuncSig,
    method: &FuncSig,
) -> (Vec<HirGenericParam>, Vec<HirWherePredicate>) {
    let subst = renamed(req, method);
    let own = |ty: &Ty| outer.normalize(ctx, &ty.substitute(&subst, Some(&conf.target_ty)));
    let mut generics = conf.generics.clone();
    let names = req.generics.iter().zip(&method.generics);
    generics.extend(names.map(|(r, m)| HirGenericParam {
        bounds: r.bounds.clone(),
        ..m.clone()
    }));
    let mut predicates = conf.where_predicates.clone();
    predicates.extend(req.where_predicates.iter().map(|p| match p {
        HirWherePredicate::Equal { lhs, rhs } => HirWherePredicate::Equal {
            lhs: own(lhs),
            rhs: own(rhs),
        },
        HirWherePredicate::Bound { ty, trait_def } => HirWherePredicate::Bound {
            ty: own(ty),
            trait_def: *trait_def,
        },
    }));
    (generics, predicates)
}

struct MethodCheck<'a> {
    ctx: &'a SemaContext,
    conf: &'a HirConformance,
    info: &'a TraitInfo,
    /// What the caller has checked. See [`promises`].
    env: &'a WhereEnv,
    /// What holds for every method of the implementation.
    outer: &'a WhereEnv,
    req: &'a FuncSig,
    method: &'a FuncSig,
}

impl MethodCheck<'_> {
    /// The parameters and the result must have the types that the trait states,
    /// with `Self` and every associated type replaced.
    fn signature(&self, bag: &mut DiagnosticBag) {
        let ctx = self.ctx;
        let subst = renamed(self.req, self.method);
        let mismatch = |required: &Ty, written: &Ty| {
            let expected = required.substitute(&subst, Some(&self.conf.target_ty));
            let expected = self.env.normalize(ctx, &expected);
            let written = self.env.normalize(ctx, written);
            let unknown = |ty: &Ty| ty.contains_error() || self.has_unknown_type(ty);
            (!unknown(&expected)
                && !unknown(&written)
                && !self.env.are_equal(ctx, &expected, &written))
            .then(|| (ctx.display_ty(&expected), ctx.display_ty(&written)))
        };
        let key = &self.method.callable_key;
        let name = &self.info.name;
        for (required, written) in self.req.params.iter().zip(&self.method.params) {
            if let Some((expected, found)) = mismatch(&required.ty, &written.ty) {
                bag.emit(
                    Diagnostic::error(format!(
                        "parameter `{}` of `{key}` has type `{found}`, expected `{expected}` to match trait `{name}`",
                        written.int_name,
                    ))
                    .with_code("E0272")
                    .with_primary_label(written.span, format!("expected `{expected}`"))
                    .with_secondary_label(self.req.span, "the trait declares the method here"),
                );
            }
        }
        if let Some((expected, found)) = mismatch(&self.req.ret_ty, &self.method.ret_ty) {
            let (what, label) = if key.is_property {
                ("type", "a property of type")
            } else {
                ("return type", "return type")
            };
            bag.emit(
                Diagnostic::error(format!(
                    "{what} of `{key}` is `{found}`, expected `{expected}` to match trait `{name}`",
                ))
                .with_code("E0273")
                .with_primary_label(self.method.span, format!("expected {label} `{expected}`"))
                .with_secondary_label(self.req.span, "the trait declares it here"),
            );
        }
    }

    /// Does an associated type of the target have no value? Then its
    /// implementation is missing or wrong, and the error is there.
    fn has_unknown_type(&self, ty: &Ty) -> bool {
        let target = &self.conf.target_ty;
        let native = builtin_iterable_item(target).is_some();
        ty.find_component(|part| {
            let Ty::AssocProj {
                base, trait_def, ..
            } = part
            else {
                return false;
            };
            **base == *target
                && !(native && is_iter_projection(part))
                && !(matches!(target, Ty::Param { .. })
                    && satisfies_trait(self.ctx, target, *trait_def, self.outer))
        })
        .is_some()
    }

    /// A caller that knows only the trait checks the conditions that the trait
    /// states. A method that needs more would run without them, for example with
    /// a value that is not `Send`. So the conditions of each method must follow
    /// from those of the trait and of the implementation.
    fn conditions(&self, bag: &mut DiagnosticBag) {
        let ctx = self.ctx;
        let bounds = self.method.generics.iter().flat_map(|p| {
            p.bounds.iter().map(|&trait_def| HirWherePredicate::Bound {
                ty: p.ty(),
                trait_def,
            })
        });
        for condition in bounds.chain(self.method.where_predicates.iter().cloned()) {
            let holds = |env: &WhereEnv| match &condition {
                HirWherePredicate::Bound { ty, trait_def } => {
                    satisfies_trait(ctx, ty, *trait_def, env)
                }
                HirWherePredicate::Equal { lhs, rhs } => env.are_equal(ctx, lhs, rhs),
            };
            let shown = || match &condition {
                HirWherePredicate::Bound { ty, trait_def } => {
                    format!("{}: {}", ctx.display_ty(ty), ctx.def_name(*trait_def))
                }
                HirWherePredicate::Equal { lhs, rhs } => {
                    format!("{} == {}", ctx.display_ty(lhs), ctx.display_ty(rhs))
                }
            };
            let key = &self.method.callable_key;
            if !holds(self.env) {
                bag.emit(
                    Diagnostic::error(format!(
                        "method `{key}` needs `{}`, which trait `{}` does not promise",
                        shown(),
                        self.info.name
                    ))
                    .with_code("E0271")
                    .with_primary_label(
                        self.method.span,
                        "a caller that knows only the trait cannot check this",
                    )
                    .with_secondary_label(self.req.span, "the trait declares the method here")
                    .with_help("add the condition to the method in the trait, or remove it here"),
                );
            } else if self.is_settled(&condition) && !holds(self.outer) {
                bag.emit(
                    Diagnostic::error(format!(
                        "`{}` does not hold, so nobody can call `{key}`",
                        shown()
                    ))
                    .with_code("E0271")
                    .with_primary_label(self.method.span, "this method can never run")
                    .with_help("remove the method, or make the condition hold"),
                );
            }
        }
    }

    /// Does the condition name no type parameter, so that it holds always or never?
    fn is_settled(&self, condition: &HirWherePredicate) -> bool {
        let settled = |ty: &Ty| !self.outer.normalize(self.ctx, ty).mentions_param();
        match condition {
            HirWherePredicate::Bound { ty, .. } => settled(ty),
            HirWherePredicate::Equal { lhs, rhs } => settled(lhs) && settled(rhs),
        }
    }
}
