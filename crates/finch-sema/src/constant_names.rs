//! Which names a `static let` can have.
//!
//! `Bird.key` and `Bird.key()` side by side would mislead, so a constant
//! cannot share its name with a function that can be called without
//! arguments. A function that needs an argument cannot be confused with it.

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use crate::collect::{FuncSig, ModuleLetInfo, SemaContext};
use crate::ids::DefId;

pub(crate) fn check(ctx: &SemaContext, bag: &mut DiagnosticBag) {
    for (&owner, constants) in &ctx.static_lets {
        for (index, id) in constants.iter().enumerate() {
            let constant = &ctx.module_lets[id];
            let mut earlier = constants[..index].iter().map(|id| &ctx.module_lets[id]);
            if let Some(first) = earlier.find(|c| c.name == constant.name) {
                let message = format!("duplicate declaration of `{}`", ctx.binding_name(*id));
                bag.emit(conflict(
                    message,
                    constant.span,
                    (first.span, "first declared here"),
                ));
            } else if let Some(case) = case_span(ctx, owner, &constant.name) {
                let message = format!(
                    "`static let {}` has the name of a case of `{}`",
                    constant.name,
                    ctx.def_name(owner)
                );
                bag.emit(
                    conflict(message, constant.span, (case, "the case is declared here"))
                        .with_help(other_name(ctx, owner, constant)),
                );
            } else {
                check_functions(ctx, owner, constant, bag);
            }
        }
    }
}

fn check_functions(
    ctx: &SemaContext,
    owner: DefId,
    constant: &ModuleLetInfo,
    bag: &mut DiagnosticBag,
) {
    let name = &constant.name;
    let same = |id: &&DefId| {
        let sig = &ctx.funcs[*id];
        sig.is_static && sig.name == *name && needs_no_argument(sig)
    };
    let own = ctx.inherent_methods.get(&owner);
    if let Some(id) = own.and_then(|ids| ids.iter().find(same)) {
        let message =
            format!("`static let {name}` has the name of a static function that needs no argument");
        let function = (ctx.funcs[id].span, "the function is declared here");
        bag.emit(
            conflict(message, constant.span, function).with_help(other_name(ctx, owner, constant)),
        );
        return;
    }
    let mut found: Vec<_> = ctx
        .impls
        .values()
        .filter(|i| i.target_nominal == Some(owner))
        .filter_map(|i| {
            let declared = ctx.traits.get(&i.trait_def?)?;
            declared.methods.iter().find(same).map(|_| (i, declared))
        })
        .collect();
    found.sort_unstable_by_key(|(i, _)| i.def_id);
    let Some((implementation, declared)) = found.first() else {
        return;
    };
    let message = format!(
        "`static let {name}` has the name of a static function of trait `{}` that needs no argument",
        declared.name
    );
    // Whoever adds the conformance later causes the conflict.
    let conformance = format!("`{}` is implemented here", declared.name);
    let (at, other) = if implementation.module_id == constant.module_id {
        (constant.span, (implementation.span, conformance.as_str()))
    } else {
        (
            implementation.span,
            (constant.span, "the constant is declared here"),
        )
    };
    bag.emit(conflict(message, at, other).with_help(other_name(ctx, owner, constant)));
}

fn needs_no_argument(sig: &FuncSig) -> bool {
    sig.params
        .iter()
        .all(|p| p.default_expr.is_some() || p.default_const.is_some() || p.is_variadic)
}

fn case_span(ctx: &SemaContext, owner: DefId, name: &str) -> Option<Span> {
    let cases = &ctx.enums.get(&owner)?.cases;
    cases.iter().find(|c| c.name == name).map(|c| c.span)
}

fn conflict(message: String, at: Span, (other, label): (Span, &str)) -> Diagnostic {
    Diagnostic::error(message)
        .with_code("E0230")
        .with_primary_label(at, "conflicting declaration here")
        .with_secondary_label(other, label)
}

/// Suggest `settingKey` for `Setting.key` only if nothing has this name.
fn other_name(ctx: &SemaContext, owner: DefId, constant: &ModuleLetInfo) -> String {
    let plain = "choose another name for the constant".to_owned();
    let Some(name) = joined(&ctx.def_name(owner), &constant.name) else {
        return plain;
    };
    let function = |id: &DefId| ctx.funcs.get(id).is_some_and(|f| f.name == name);
    let fields = ctx
        .structs
        .get(&owner)
        .map(|s| &s.fields)
        .or_else(|| ctx.classes.get(&owner).map(|c| &c.fields));
    let inherent = ctx.inherent_methods.get(&owner);
    let taken = ctx.static_let(owner, &name).is_some()
        || case_span(ctx, owner, &name).is_some()
        || fields.is_some_and(|f| f.iter().any(|f| f.name == name))
        || inherent.is_some_and(|ids| ids.iter().any(function))
        || ctx.traits.values().any(|t| t.methods.iter().any(function));
    if taken {
        plain
    } else {
        format!("choose another name for the constant, such as `{name}`")
    }
}

/// `Setting` and `key` give `settingKey`. A name such as `URL` or `Asn1Tag`
/// has no obvious first word, so only a plain first capital is lowered.
fn joined(owner: &str, name: &str) -> Option<String> {
    let mut owner = owner.chars();
    let first = owner.next().filter(char::is_ascii_uppercase)?;
    let rest = owner.as_str();
    if !rest.starts_with(|c: char| c.is_ascii_lowercase()) {
        return None;
    }
    let mut name = name.chars();
    let start = name.next().filter(char::is_ascii_lowercase)?;
    Some(format!(
        "{}{rest}{}{}",
        first.to_ascii_lowercase(),
        start.to_ascii_uppercase(),
        name.as_str()
    ))
}
