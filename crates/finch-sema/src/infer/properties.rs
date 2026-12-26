//! Resolve a property once, whether it follows `.` or `?.`. Only the
//! optional receiver and the type of the overall expression differ.

use super::{CallContext, FnChecker, OptionalMember, ast};
use crate::collect::{FuncSig, SemaContext};
use crate::hints::{self, WithHint};
use crate::hir::{HirExpr, HirExprKind, bind_generics};
use crate::traits::{TraitMethod, check_existential_object_safety, satisfies_trait};
use crate::{CallableKey, DefId, Diagnostic, ModuleId, Span, Ty, WellKnown};

/// A builtin's index is local to its receiver type. Its source name is
/// retained for diagnostics, navigation and intrinsic lowering.
fn builtin(ty: &Ty, name: &str) -> Option<(usize, Ty)> {
    match (ty, name) {
        (Ty::String | Ty::Array(_) | Ty::Dict(..) | Ty::Set(_), "count") => Some((0, Ty::int())),
        (Ty::String | Ty::Array(_) | Ty::Dict(..) | Ty::Set(_), "isEmpty") => Some((1, Ty::Bool)),
        (Ty::String, "utf8" | "utf16" | "utf32" | "scalars") => {
            let (index, view) = match name {
                "utf8" => (2, WellKnown::Utf8View),
                "utf16" => (4, WellKnown::Utf16View),
                "utf32" => (5, WellKnown::Utf32View),
                _ => (3, WellKnown::ScalarView),
            };
            Some((index, Ty::well_known_opaque(view, vec![])))
        }
        (Ty::Array(elem), "first") => Some((2, Ty::optional((**elem).clone()))),
        (Ty::Array(elem), "last") => Some((3, Ty::optional((**elem).clone()))),
        (Ty::Optional(_), "isSome") | (Ty::Result { .. }, "isOk") => Some((0, Ty::Bool)),
        (Ty::Optional(_), "isNone") | (Ty::Result { .. }, "isErr") => Some((1, Ty::Bool)),
        (Ty::Opaque { args, .. }, _) if ty.is_range() => {
            let bound = args.first()?;
            match name {
                "lowerBound" => Some((0, bound.clone())),
                "upperBound" => Some((1, bound.clone())),
                "isEmpty" if matches!(bound, Ty::Int(_)) => Some((2, Ty::Bool)),
                _ => None,
            }
        }
        (Ty::Opaque { def, .. }, "count") if WellKnown::is_string_view(*def) => {
            Some((0, Ty::int()))
        }
        (Ty::Opaque { def, .. }, "isEmpty") if WellKnown::is_string_view(*def) => {
            Some((1, Ty::Bool))
        }
        (Ty::Float64, "isNaN") => Some((0, Ty::Bool)),
        (Ty::Float64, "isInfinite") => Some((1, Ty::Bool)),
        (Ty::Float64, "isFinite") => Some((2, Ty::Bool)),
        (Ty::Float64, "isSignNegative") => Some((3, Ty::Bool)),
        _ => None,
    }
}

/// Resolve once, then move the receiver into the selected operation.
/// This keeps direct reads and calls of function-valued fields identical.
pub(crate) struct Property {
    pub(crate) ty: Ty,
    access: Access,
    /// The type that declares it, unless anybody can read it.
    private_to: Option<DefId>,
}

/// A native, stored or computed property that the type itself has.
pub(crate) fn own_property(ctx: &SemaContext, ty: &Ty, name: &str) -> Option<Property> {
    let native = builtin(ty, name).map(|(index, ty)| Property {
        ty,
        access: Access::Stored {
            index,
            class: false,
            weak: false,
        },
        private_to: None,
    });
    native.or_else(|| declared(ctx, ty, name))
}

fn declared(ctx: &SemaContext, ty: &Ty, name: &str) -> Option<Property> {
    if let Ty::Tuple(fields) = ty {
        let (index, element) = fields
            .iter()
            .enumerate()
            .find(|(_, f)| f.label.as_deref() == Some(name))?;
        return Some(Property {
            ty: element.ty.clone(),
            access: Access::Tuple(index as u32),
            private_to: None,
        });
    }
    let (Ty::Struct { def, args } | Ty::Class { def, args }) = ty else {
        return None;
    };
    let (access, member_ty, vis) =
        if let Some(f) = ctx.stored_fields(*def).iter().find(|f| f.name == name) {
            let access = Access::Stored {
                index: f.index,
                class: matches!(ty, Ty::Class { .. }),
                weak: f.is_weak,
            };
            (access, &f.ty, f.vis)
        } else {
            let mut computed = ctx.computed_properties(*def).iter();
            let prop = computed.find(|p| p.name == name)?;
            (Access::Getter(prop.def_id), &prop.ty, prop.vis)
        };
    let ty = if args.is_empty() {
        member_ty.clone()
    } else {
        let subst = bind_generics(ctx.nominal_generics(*def), args);
        member_ty.substitute(&subst, None)
    };
    Some(Property {
        ty,
        access,
        private_to: (!vis.is_pub()).then_some(*def),
    })
}

enum Access {
    Tuple(u32),
    Stored {
        index: usize,
        class: bool,
        weak: bool,
    },
    Getter(DefId),
}

impl Property {
    pub(crate) fn is_visible_in(&self, ctx: &SemaContext, module: ModuleId) -> bool {
        self.private_to
            .is_none_or(|owner| ctx.def_module(owner) == Some(module))
    }

    pub(super) fn read(self, rec: HirExpr, field: &ast::Ident, span: Span) -> HirExpr {
        let receiver = Box::new(rec);
        let kind = match self.access {
            Access::Tuple(index) => HirExprKind::TupleIndex { receiver, index },
            Access::Stored { index, class, weak } => HirExprKind::FieldAccess {
                receiver,
                field_index: index,
                field_name: field.name.clone(),
                is_class_field: class,
                is_weak: weak,
            },
            Access::Getter(prop_def) => HirExprKind::ComputedPropAccess { receiver, prop_def },
        };
        HirExpr {
            kind,
            ty: self.ty,
            span,
        }
    }
}

/// Whether the box of `ty` selects the method. An implementation for `any A`
/// or for every `T: A` also has methods for a box. They get the box itself.
pub(super) fn is_erased(hit: &TraitMethod, ty: &Ty) -> bool {
    hit.conformance.is_none() && matches!(ty, Ty::Existential { .. })
}

impl FnChecker<'_> {
    pub(super) fn optional_receiver(
        &mut self,
        expr: &HirExpr,
        member: &str,
        span: Span,
    ) -> Option<Ty> {
        let ty = self.where_env.normalize(self.ctx, &expr.ty);
        let diagnostic = match ty {
            Ty::Optional(inner) => return Some(*inner),
            Ty::Error => return None,
            Ty::Result { .. } => Diagnostic::error(format!(
                "optional chaining `?.` requires an optional `T?`, but receiver has `Result` type `{}`",
                self.ctx.display_ty(&ty)
            ))
            .with_primary_label(span, "cannot use `?.` on a `Result`")
            .with_help(format!("propagate the result first with parentheses: `(expr?).{member}`")),
            _ => Diagnostic::error(format!(
                "optional chaining `?.` requires an optional receiver, found `{}`",
                self.ctx.display_ty(&ty)
            ))
            .with_primary_label(span, "use `.` instead of `?.` on a non-optional value"),
        };
        self.bag.emit(diagnostic.with_code("E0360"));
        None
    }

    pub(super) fn check_optional_chain(
        &mut self,
        receiver: &ast::Expr,
        member: &OptionalMember,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let rec = self.check_expr(receiver, None);
        match member {
            OptionalMember::TupleIndex {
                index,
                span: index_span,
            } => {
                let Some(ty) = self.optional_receiver(&rec, &index.to_string(), span) else {
                    return HirExpr::error(span);
                };
                self.conditional_member(rec, ty, span, |this, inner| {
                    this.tuple_member(inner, *index, *index_span, span)
                })
            }
            OptionalMember::Field(field) => {
                let Some(ty) = self.optional_receiver(&rec, &field.name, span) else {
                    return HirExpr::error(span);
                };
                self.conditional_member(rec, ty, span, |this, inner| {
                    let ty = inner.ty.clone();
                    let hint = CallContext::Chained(expected).payload();
                    this.check_property(inner, ty, field, hint, span)
                })
            }
        }
    }

    pub(super) fn tuple_member(
        &mut self,
        rec: HirExpr,
        index: u32,
        index_span: Span,
        span: Span,
    ) -> HirExpr {
        let ty = self.where_env.normalize(self.ctx, &rec.ty);
        let diagnostic = match &ty {
            Ty::Tuple(fields) => {
                if let Some(f) = fields.get(index as usize) {
                    let ty = f.ty.clone();
                    return HirExpr {
                        kind: HirExprKind::TupleIndex {
                            receiver: Box::new(rec),
                            index,
                        },
                        ty,
                        span,
                    };
                }
                Diagnostic::error(format!(
                    "tuple index `.{index}` out of range for tuple of length {}",
                    fields.len()
                ))
                .with_primary_label(index_span, "out of bounds")
            }
            Ty::Error => return HirExpr::error(span),
            _ => Diagnostic::error(format!(
                "cannot use tuple index `.{index}` on non-tuple type `{}`",
                self.ctx.display_ty(&ty)
            ))
            .with_primary_label(index_span, "not a tuple"),
        };
        self.bag.emit(diagnostic.with_code("E0355"));
        HirExpr::error(span)
    }

    pub(super) fn declared_property(
        &mut self,
        rec: &HirExpr,
        ty: &Ty,
        field: &ast::Ident,
    ) -> Option<Property> {
        let name = field.name.as_str();
        let property = declared(self.ctx, ty, name)?;
        let stored = matches!(property.access, Access::Stored { .. });
        if !property.is_visible_in(self.ctx, self.module_id)
            && let Some(owner) = property.private_to
        {
            let what = if stored { "field" } else { "property" };
            let class = matches!(ty, Ty::Class { .. });
            let kind = if class { "class" } else { "struct" };
            let owner = self.ctx.def_name(owner);
            self.bag.emit(
                Diagnostic::error(format!("{what} `{name}` of {kind} `{owner}` is private"))
                    .with_code("E0339")
                    .with_primary_label(field.span, format!("private {what}")),
            );
        }
        if stored && self.ctx.is_actor(ty) {
            self.check_actor_field(rec, name, field.span);
        }
        Some(property)
    }

    /// The property `field` that a trait of the receiver declares. It is a
    /// method without parameters. `Err` says that the error is reported.
    pub(super) fn trait_property(
        &mut self,
        ty: &Ty,
        field: &ast::Ident,
    ) -> Result<Option<TraitMethod>, ()> {
        let accept = |sig: &FuncSig| sig.callable_key.is_property.then(Vec::new);
        let key = CallableKey::property(&field.name);
        let hit = self.select_trait_member(ty, &key, accept, false, field.span)?;
        if let Some(hit) = &hit
            && is_erased(hit, ty)
            && !check_existential_object_safety(
                &self.ctx.funcs[&hit.method],
                &self.ctx.def_name(hit.trait_def),
                field.span,
                self.bag,
            )
        {
            return Err(());
        }
        Ok(hit)
    }

    pub(super) fn read_trait_property(
        &mut self,
        rec: HirExpr,
        ty: &Ty,
        hit: &TraitMethod,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        self.check_trait_method_call(
            Some(rec),
            ty,
            hit.conformance,
            hit.trait_def,
            hit.method,
            &[],
            &[],
            &hit.mapping,
            CallContext::Direct(expected),
            is_erased(hit, ty),
            span,
        )
    }

    pub(super) fn check_property(
        &mut self,
        rec: HirExpr,
        rec_ty: Ty,
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let name = field.name.as_str();
        if builtin(&rec_ty, name).is_some()
            && let Some(property) = own_property(self.ctx, &rec_ty, name)
        {
            return property.read(rec, field, span);
        }
        if let Some(property) = self.declared_property(&rec, &rec_ty, field) {
            return property.read(rec, field, span);
        }
        if let Some(def) = rec_ty.nominal_def() {
            if name == "drop"
                && satisfies_trait(self.ctx, &rec_ty, WellKnown::Drop.def_id(), &self.where_env)
            {
                self.bag.emit(
                    Diagnostic::error("cannot reference `Drop.drop` as a bound method")
                        .with_code("E0276")
                        .with_primary_label(
                            field.span,
                            "only the runtime may invoke `Drop.drop()`",
                        ),
                );
                return HirExpr::error(span);
            }
            // An ordinary member reference may form a bound method. Calls
            // through `?.` have their own argument and overload resolution.
            if let Some(methods) = self.ctx.inherent_methods.get(&def) {
                let mut candidates = methods.iter().copied().filter(|m| {
                    let sig = &self.ctx.funcs[m];
                    !sig.is_static && sig.name == name
                });
                if let (Some(method), None) = (candidates.next(), candidates.next()) {
                    return self.function_reference(
                        method,
                        Some((rec, rec_ty, field.span)),
                        expected,
                        span,
                    );
                }
            }
        }
        match self.trait_property(&rec_ty, field) {
            Ok(Some(hit)) => return self.read_trait_property(rec, &rec_ty, &hit, expected, span),
            Ok(None) => {}
            Err(()) => return HirExpr::error(span),
        }
        if !rec_ty.is_error() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "value of type `{}` has no member `{name}`",
                    self.ctx.display_ty(&rec_ty)
                ))
                .with_code("E0341")
                .with_primary_label(field.span, "unknown field or property")
                .with_hint(hints::property(&rec_ty, name)),
            );
        }
        HirExpr::error(span)
    }
}
