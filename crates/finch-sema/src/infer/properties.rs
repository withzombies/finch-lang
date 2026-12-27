//! Resolve a property once, whether it follows `.` or `?.`. Only the
//! optional receiver and the type of the overall expression differ.

use super::{CallContext, FnChecker, OptionalMember, ResolvedCall, ast};
use crate::collect::{FuncSig, SemaContext};
use crate::hints::{self, WithHint};
use crate::hir::{HirExpr, HirExprKind, bind_generics};
use crate::presentation::native_doc;
use crate::traits::{TraitMethod, check_existential_object_safety, satisfies_trait};
use crate::{CallableKey, DefId, Diagnostic, ModuleId, Span, Ty, Vis, WellKnown};
use finch_diagnostics::codes;

/// A property that the compiler supplies for a type without a declaration.
/// A read of one is a [`HirExprKind::FieldAccess`] that names it, so later
/// stages match this identity instead of the spelling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BuiltinProperty {
    Count,
    IsEmpty,
    Utf8,
    Utf16,
    Utf32,
    Scalars,
    First,
    Last,
    IsSome,
    IsNone,
    IsOk,
    IsErr,
    Float(FloatTest),
}

/// A question about the IEEE 754 class of a `Float64`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FloatTest {
    IsNaN,
    IsInfinite,
    IsFinite,
    IsSignNegative,
}

/// The fields that a range stores, in order. They are ordinary stored fields
/// and not built-in properties.
pub const RANGE_BOUNDS: [&str; 2] = ["lowerBound", "upperBound"];

/// The type of the bounds of a range.
pub fn range_bound(ty: &Ty) -> Option<&Ty> {
    match ty {
        Ty::Opaque { args, .. } if ty.is_range() => args.first(),
        _ => None,
    }
}

fn is_string_view(ty: &Ty) -> bool {
    matches!(ty, Ty::Opaque { def, .. } if WellKnown::is_string_view(*def))
}

impl BuiltinProperty {
    /// Every property, in the order in which the reference lists them.
    const ALL: [Self; 16] = [
        Self::Count,
        Self::IsEmpty,
        Self::Utf8,
        Self::Utf16,
        Self::Utf32,
        Self::Scalars,
        Self::First,
        Self::Last,
        Self::IsSome,
        Self::IsNone,
        Self::IsOk,
        Self::IsErr,
        Self::Float(FloatTest::IsNaN),
        Self::Float(FloatTest::IsInfinite),
        Self::Float(FloatTest::IsFinite),
        Self::Float(FloatTest::IsSignNegative),
    ];

    /// The name in source.
    pub fn name(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::IsEmpty => "isEmpty",
            Self::Utf8 => "utf8",
            Self::Utf16 => "utf16",
            Self::Utf32 => "utf32",
            Self::Scalars => "scalars",
            Self::First => "first",
            Self::Last => "last",
            Self::IsSome => "isSome",
            Self::IsNone => "isNone",
            Self::IsOk => "isOk",
            Self::IsErr => "isErr",
            Self::Float(FloatTest::IsNaN) => "isNaN",
            Self::Float(FloatTest::IsInfinite) => "isInfinite",
            Self::Float(FloatTest::IsFinite) => "isFinite",
            Self::Float(FloatTest::IsSignNegative) => "isSignNegative",
        }
    }

    fn belongs_to(self, ty: &Ty) -> bool {
        let sized = matches!(ty, Ty::String | Ty::Array(_) | Ty::Dict(..) | Ty::Set(_))
            || is_string_view(ty);
        match self {
            Self::Count => sized,
            // Only integers can tell whether any value lies between two bounds.
            Self::IsEmpty => sized || matches!(range_bound(ty), Some(Ty::Int(_))),
            Self::Utf8 | Self::Utf16 | Self::Utf32 | Self::Scalars => matches!(ty, Ty::String),
            Self::First | Self::Last => matches!(ty, Ty::Array(_)),
            Self::IsSome | Self::IsNone => matches!(ty, Ty::Optional(_)),
            Self::IsOk | Self::IsErr => matches!(ty, Ty::Result { .. }),
            Self::Float(_) => matches!(ty, Ty::Float64),
        }
    }

    /// The built-in property `name` of a value of type `ty`.
    pub fn of(ty: &Ty, name: &str) -> Option<Self> {
        Self::all_for(ty).find(|property| property.name() == name)
    }

    /// The built-in properties of a value of type `ty`.
    pub fn all_for(ty: &Ty) -> impl Iterator<Item = Self> + '_ {
        Self::ALL.into_iter().filter(|p| p.belongs_to(ty))
    }

    /// The type of the property when `receiver` has it.
    pub fn ty(self, receiver: &Ty) -> Ty {
        let view = |view| Ty::well_known_opaque(view, vec![]);
        match (self, receiver) {
            (Self::Count, _) => Ty::int(),
            (Self::Utf8, _) => view(WellKnown::Utf8View),
            (Self::Utf16, _) => view(WellKnown::Utf16View),
            (Self::Utf32, _) => view(WellKnown::Utf32View),
            (Self::Scalars, _) => view(WellKnown::ScalarView),
            (Self::First | Self::Last, Ty::Array(element)) => Ty::optional((**element).clone()),
            (Self::First | Self::Last, _) => Ty::Error,
            (
                Self::IsEmpty
                | Self::IsSome
                | Self::IsNone
                | Self::IsOk
                | Self::IsErr
                | Self::Float(_),
                _,
            ) => Ty::Bool,
        }
    }

    /// The row of `stdlib/native-docs.tsv` that explains the property, if
    /// the text is the same for every receiver.
    pub fn doc_key(self) -> Option<String> {
        match self {
            Self::Float(_) => Some(format!("Float64.{}", self.name())),
            _ => None,
        }
    }

    /// The explanation for the editor and the reference.
    pub fn doc(self, receiver: &Ty) -> &'static str {
        match (self, receiver) {
            (Self::Count, Ty::String) => "Number of extended grapheme clusters in this string.",
            (Self::Count, Ty::Array(_)) => "Number of elements in the array.",
            (Self::Count, Ty::Dict(..) | Ty::Set(_)) => "Number of entries in the collection.",
            (Self::Count, _) => "Number of units in this view.",
            (Self::IsEmpty, Ty::String) => "Returns `true` if the string has zero bytes.",
            (Self::IsEmpty, Ty::Array(_)) => "Returns `true` if the array is empty.",
            (Self::IsEmpty, Ty::Dict(..) | Ty::Set(_)) => {
                "Returns `true` if the collection is empty."
            }
            (Self::IsEmpty, _) if receiver.is_range() => {
                "Returns `true` if a range of integers contains no value."
            }
            (Self::IsEmpty, _) => "Returns `true` if this view is empty.",
            (Self::Utf8, _) => "UTF-8 byte view of the string.",
            (Self::Utf16, _) => "UTF-16 code units. Supplementary scalars occupy two units.",
            (Self::Utf32, _) => "UTF-32 code units, one per Unicode scalar.",
            (Self::Scalars, _) => "Unicode scalar value view of the string.",
            (Self::First, _) => "First element of the array, or `nil` if empty.",
            (Self::Last, _) => "Last element of the array, or `nil` if empty.",
            (Self::IsSome, _) => "Returns `true` if the optional holds a value.",
            (Self::IsNone, _) => "Returns `true` if the optional is `nil`.",
            (Self::IsOk, _) => "Returns `true` if this result is `.ok`.",
            (Self::IsErr, _) => "Returns `true` if this result is `.err`.",
            (Self::Float(_), _) => {
                let row = self.doc_key().and_then(|key| native_doc(&key));
                row.unwrap_or_default()
            }
        }
    }

    /// Whether nothing runs between finding the receiver and reading this
    /// from it, so that the owner of a stored receiver can keep the only
    /// claim. A view of a string holds the string, and a number is copied.
    pub fn reads_in_place(self) -> bool {
        match self {
            Self::Count
            | Self::IsEmpty
            | Self::First
            | Self::Last
            | Self::IsSome
            | Self::IsNone
            | Self::IsOk
            | Self::IsErr => true,
            Self::Utf8 | Self::Utf16 | Self::Utf32 | Self::Scalars | Self::Float(_) => false,
        }
    }

    /// A part number for comparing two reads of one receiver. A range stores
    /// its bounds in parts 0 and 1, so no property takes those.
    fn part(self) -> usize {
        let position = Self::ALL.iter().position(|p| *p == self);
        RANGE_BOUNDS.len() + position.unwrap_or(Self::ALL.len())
    }

    /// A read of this property of `receiver`.
    pub(crate) fn read(
        self,
        receiver: Box<HirExpr>,
        ty: Ty,
        name_span: Span,
        span: Span,
    ) -> HirExpr {
        HirExpr {
            kind: HirExprKind::FieldAccess {
                receiver,
                field_index: self.part(),
                field_name: self.name().to_owned(),
                name_span,
                builtin: Some(self),
                is_class_field: false,
                is_weak: false,
            },
            ty,
            span,
        }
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
    native(ty, name).or_else(|| declared(ctx, ty, name))
}

/// A built-in property, or a bound that a range stores.
fn native(ty: &Ty, name: &str) -> Option<Property> {
    let (ty, access) = if let Some(property) = BuiltinProperty::of(ty, name) {
        (property.ty(ty), Access::Builtin(property))
    } else {
        let index = RANGE_BOUNDS.iter().position(|bound| *bound == name)?;
        let access = Access::Stored {
            index,
            class: false,
            weak: false,
        };
        (range_bound(ty)?.clone(), access)
    };
    Some(Property {
        ty,
        access,
        private_to: None,
    })
}

/// A stored field or computed property that the declaration of `ty` names,
/// or a labeled tuple element. Nothing is reported.
pub(super) fn declared(ctx: &SemaContext, ty: &Ty, name: &str) -> Option<Property> {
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
    Builtin(BuiltinProperty),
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
        self.private_to.is_none_or(|owner| {
            let home = ctx.def_module(owner);
            home.is_some_and(|home| ctx.can_see(Vis::Private, home, module))
        })
    }

    /// The index of a stored field and whether it is `weak`. A computed
    /// property has no storage to assign.
    pub(super) fn stored_field(&self) -> Option<(usize, bool)> {
        match self.access {
            Access::Stored { index, weak, .. } => Some((index, weak)),
            Access::Builtin(_) | Access::Tuple(_) | Access::Getter(_) => None,
        }
    }

    pub(super) fn read(self, rec: HirExpr, field: &ast::Ident, span: Span) -> HirExpr {
        let receiver = Box::new(rec);
        let kind = match self.access {
            Access::Builtin(property) => return property.read(receiver, self.ty, field.span, span),
            Access::Tuple(index) => HirExprKind::TupleIndex { receiver, index },
            Access::Stored { index, class, weak } => HirExprKind::FieldAccess {
                receiver,
                field_index: index,
                field_name: field.name.clone(),
                name_span: field.span,
                builtin: None,
                is_class_field: class,
                is_weak: weak,
            },
            Access::Getter(prop_def) => HirExprKind::ComputedPropAccess {
                receiver,
                prop_def,
                name_span: field.span,
            },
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

/// How a program names `Drop.drop`.
#[derive(Clone, Copy)]
pub(super) enum DropUse {
    Call,
    Property,
    Selector,
}

impl FnChecker<'_> {
    /// Only the runtime runs `Drop.drop`, on the final release. Refuses the
    /// member `name` of a `Drop` type if it is `drop`, before any lookup, so
    /// that no other method of that name is reached either.
    pub(super) fn refuse_drop_member(
        &mut self,
        rec_ty: &Ty,
        name: &str,
        used: DropUse,
        span: Span,
    ) -> bool {
        let drop = WellKnown::DropMethod.def_id();
        if self.ctx.funcs.get(&drop).is_none_or(|sig| sig.name != name)
            || !satisfies_trait(self.ctx, rec_ty, WellKnown::Drop.def_id(), &self.where_env)
        {
            return false;
        }
        let (message, label) = match used {
            DropUse::Call => {
                self.bag.emit(hints::runtime_only_drop(span));
                return true;
            }
            DropUse::Property => (
                "cannot reference `Drop.drop` as a bound method",
                "only the runtime may invoke `Drop.drop()`",
            ),
            DropUse::Selector => (
                "cannot take `Drop.drop` as a bound method",
                "only the runtime may call `Drop.drop()`",
            ),
        };
        self.bag.emit(
            Diagnostic::error(message)
                .with_code(codes::E0276)
                .with_primary_label(span, label),
        );
        true
    }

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
        self.bag.emit(diagnostic.with_code(codes::E0360));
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
        self.bag.emit(diagnostic.with_code(codes::E0355));
        HirExpr::error(span)
    }

    pub(super) fn declared_property(
        &mut self,
        rec: &HirExpr,
        ty: &Ty,
        field: &ast::Ident,
    ) -> Option<Property> {
        let property = declared(self.ctx, ty, &field.name)?;
        self.check_property_access(&property, rec, ty, field);
        Some(property)
    }

    /// A read and a write meet the same two rules: a private member stays in
    /// its module, and a stored field of an actor stays behind `self`.
    pub(super) fn check_property_access(
        &mut self,
        property: &Property,
        rec: &HirExpr,
        ty: &Ty,
        field: &ast::Ident,
    ) {
        let name = field.name.as_str();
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
                    .with_code(codes::E0339)
                    .with_primary_label(field.span, format!("private {what}")),
            );
        }
        if stored && self.ctx.is_actor(ty) {
            self.check_actor_field(rec, name, field.span);
        }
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
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let call = ResolvedCall {
            receiver: Some(rec),
            type_args: &[],
            args: &[],
            param_mapping: &hit.mapping,
            expected: CallContext::Direct(expected),
            span,
        };
        self.check_trait_method_call(ty, hit, is_erased(hit, ty), call)
            .named(field, &[])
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
        if let Some(property) = native(&rec_ty, name) {
            return property.read(rec, field, span);
        }
        if let Some(property) = self.declared_property(&rec, &rec_ty, field) {
            return property.read(rec, field, span);
        }
        if let Some(def) = rec_ty.nominal_def() {
            if self.refuse_drop_member(&rec_ty, name, DropUse::Property, field.span) {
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
            Ok(Some(hit)) => {
                return self.read_trait_property(rec, &rec_ty, &hit, field, expected, span);
            }
            Ok(None) => {}
            Err(()) => return HirExpr::error(span),
        }
        if !rec_ty.is_error() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "value of type `{}` has no member `{name}`",
                    self.ctx.display_ty(&rec_ty)
                ))
                .with_code(codes::E0341)
                .with_primary_label(field.span, "unknown field or property")
                .with_hint(hints::property(&rec_ty, name)),
            );
        }
        HirExpr::error(span)
    }
}
