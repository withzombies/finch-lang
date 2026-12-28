//! Whether a type is `Send` (`guide/src/isolation-and-sending.md#value-sharing-with-send`).
//!
//! One walk answers for the checker and for lowering. They keep declarations
//! in different tables, and a [`Lookup`] is all that they supply.

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::hir::{HirGenericParam, SendCondition, TypeFacts, TypedPackage};
use crate::ids::{DefId, WellKnown};
use crate::isolation::{ReferenceSharing, StoredFields, class_sharing, reference_sharing};
use crate::ty::Ty;
use crate::updates::Declarations;

/// What the walk cannot read from the type itself.
trait Lookup {
    /// When the declared type `def` is `Send`, if its facts can tell.
    fn condition(&self, def: DefId, path: &StoredFields) -> Option<&SendCondition>;

    /// What `def` stores. A type of the runtime has no declaration.
    fn declaration(&self, def: DefId) -> Option<Stored<'_>>;

    /// Replaces an associated type by the one that its implementation chose.
    fn normalize(&self, ty: &Ty) -> Ty;

    /// Whether a type that stays open is known to be `Send`.
    fn has_bound(&self, open: &Ty) -> bool;
}

struct Stored<'a> {
    generics: &'a [HirGenericParam],
    parts: Vec<&'a Ty>,
    /// A struct or an enum always depends on its parts.
    sharing: ReferenceSharing<'a>,
}

fn walk(ty: &Ty, lookup: &impl Lookup, path: &mut StoredFields) -> bool {
    match ty {
        Ty::Error | Ty::Void | Ty::Never | Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::String => true,
        // A plain function type admits mutable captures. `& Send` was checked
        // where the closure was converted to it.
        Ty::Fn { is_send, .. } | Ty::Existential { is_send, .. } => *is_send,
        Ty::Array(_)
        | Ty::Set(_)
        | Ty::Optional(_)
        | Ty::Dict(..)
        | Ty::Result { .. }
        | Ty::Tuple(_) => ty.all_children(|part| walk(part, lookup, path)),
        Ty::Struct { def, args }
        | Ty::Class { def, args }
        | Ty::Enum { def, args }
        | Ty::Opaque { def, args } => {
            if let Some(condition) = lookup.condition(*def, path) {
                return condition.holds_for(args, |arg| walk(arg, lookup, path));
            }
            // What is not loaded cannot be shown to be `Send`.
            lookup.declaration(*def).is_some_and(|stored| {
                stored.sharing.allows(|| {
                    let parts = stored.parts.into_iter();
                    path.all_parts(ty, stored.generics, parts, |part, path| {
                        walk(part, lookup, path)
                    })
                })
            })
        }
        // The path goes along, because the chosen type can store this one.
        Ty::Param { .. } | Ty::AssocProj { .. } => match lookup.normalize(ty) {
            open @ (Ty::Param { .. } | Ty::AssocProj { .. }) => lookup.has_bound(&open),
            known => walk(&known, lookup, path),
        },
        Ty::SelfTy | Ty::Infer(_) => false,
    }
}

/// Whether `ty` is `Send` where the conditions of `where_env` hold.
pub fn is_ty_send(ctx: &SemaContext, ty: &Ty, where_env: &WhereEnv) -> bool {
    let ty = where_env.normalize(ctx, ty);
    walk(
        &ty,
        &Checked { ctx, where_env },
        &mut StoredFields::default(),
    )
}

struct Checked<'a> {
    ctx: &'a SemaContext,
    where_env: &'a WhereEnv,
}

impl Lookup for Checked<'_> {
    /// The isolation pass has not derived the facts of this package while its
    /// bodies are checked, so what the type stores decides until then.
    ///
    /// That includes the imported types that it stores. The facts of `Slot<E>`
    /// refuse a field of type `E.Conn`, but the holder of a `Slot<Notes>` names
    /// the implementation, and the type that it chose may be `Send`.
    fn condition(&self, def: DefId, path: &StoredFields) -> Option<&SendCondition> {
        let nominal = || (self.ctx.type_facts.get(&def)).filter(|_| !path.in_holder());
        let handle = self.ctx.opaques.get(&def).map(|opaque| &opaque.facts);
        handle.or_else(nominal).map(TypeFacts::send_condition)
    }

    fn declaration(&self, def: DefId) -> Option<Stored<'_>> {
        let class = self.ctx.classes.get(&def);
        Some(Stored {
            generics: self.ctx.nominal_generics(def),
            parts: self.ctx.stored_parts(def)?.map(|part| part.ty).collect(),
            sharing: class.map_or(ReferenceSharing::CheckFields, |class| {
                class_sharing(self.ctx, class)
            }),
        })
    }

    fn normalize(&self, ty: &Ty) -> Ty {
        self.where_env.normalize(self.ctx, ty)
    }

    fn has_bound(&self, open: &Ty) -> bool {
        (self.where_env).has_bound(self.ctx, open, WellKnown::Send.def_id())
    }
}

/// Whether `ty`, which has no type parameter left, is `Send` in the finished
/// `package`. Lowering marks its layouts with this answer.
pub fn is_concrete_ty_send(
    package: &TypedPackage,
    declarations: &impl Declarations,
    ty: &Ty,
) -> bool {
    let finished = Finished {
        package,
        declarations,
    };
    walk(ty, &finished, &mut StoredFields::default())
}

struct Finished<'a, D> {
    package: &'a TypedPackage,
    declarations: &'a D,
}

impl<D: Declarations> Lookup for Finished<'_, D> {
    /// `Never` is the answer for a declaration whose arguments are open. With
    /// `E.Conn` known, its fields can still turn out to be `Send`.
    fn condition(&self, def: DefId, _: &StoredFields) -> Option<&SendCondition> {
        let condition = self.package.type_facts.get(&def)?.send_condition();
        let is_final = *condition != SendCondition::Never || self.declarations.name(def).is_none();
        is_final.then_some(condition)
    }

    fn declaration(&self, def: DefId) -> Option<Stored<'_>> {
        let parts = if let Some(found) = self.declarations.enumeration(def) {
            found.cases.iter().flat_map(|case| &case.payload).collect()
        } else {
            self.declarations.name(def)?;
            let fields = self.declarations.fields(def).iter();
            fields.map(|field| &field.ty).collect()
        };
        let class = self.declarations.class(def);
        Some(Stored {
            generics: self.declarations.generics(def),
            parts,
            sharing: class.map_or(ReferenceSharing::CheckFields, |class| {
                let fields = class.fields.iter();
                reference_sharing(
                    class.is_actor(),
                    fields.map(|f| (f.name.as_str(), f.is_var, f.is_weak)),
                    || {
                        let mut found = self.package.conformances_for(WellKnown::Cursor.def_id());
                        found.any(|found| found.target_ty.nominal_def() == Some(def))
                    },
                )
            }),
        })
    }

    fn normalize(&self, ty: &Ty) -> Ty {
        self.declarations.normalize(ty.clone())
    }

    fn has_bound(&self, _: &Ty) -> bool {
        false
    }
}
