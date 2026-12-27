//! Synthesized memberwise `init` and `copy` operations for structs and classes.

use finch_diagnostics::Span;
use finch_syntax::ast::TypeDeclKind;

use super::{DefKind, FieldInfo, FuncSig, ParamSig, SemaContext};
use crate::derive::declared;
use crate::hir::{ConstValue, FuncKind, Memberwise, Vis};
use crate::ids::{DefId, ModuleId, PackageId};
use crate::ty::Ty;

/// Computes the generated memberwise `init` and `copy` of structs and the
/// module-private memberwise `init` of classes and actors, following
/// `guide/src/structs-and-classes.md`. The ids are sorted because each
/// operation takes the next free id, which has to be the same in every run.
pub(super) fn synthesize_memberwise_ops(ctx: &mut SemaContext) {
    let ids = [declared(&ctx.structs), declared(&ctx.classes)].concat();
    for id in ids {
        let Some(record) = ctx.record(id).filter(|r| !r.has_explicit_init).cloned() else {
            continue;
        };
        let is_struct = record.kind == TypeDeclKind::Struct;
        if is_struct
            && record.fields.iter().any(|f| {
                f.ty.is_noncopyable() || crate::noncopyable::noncopyable_payload(&f.ty).is_some()
            })
        {
            continue;
        }
        // The operations of a public struct are public if a caller elsewhere
        // can leave out every private field.
        let is_public = is_struct
            && record.vis.is_pub()
            && (record.fields.iter()).all(|f| f.vis.is_pub() || f.has_default());
        let owner = Synthesized {
            def: id,
            ty: record.self_ty(),
            scope: (record.module_id, record.package_id),
            fields: &record.fields,
            vis: if is_public { Vis::Pub } else { Vis::Private },
            span: record.span,
        };
        owner.register(ctx, DefKind::SynthesizedInit);
        let copy_def = is_struct.then(|| owner.register(ctx, DefKind::SynthesizedCopy));
        let vis = owner.vis;
        if let Some(record) = ctx.record_mut(id) {
            record.memberwise = Some(Memberwise { copy_def, vis });
        }
    }
}

/// A type whose memberwise operations have one parameter per stored field.
pub(super) struct Synthesized<'a> {
    def: DefId,
    ty: Ty,
    scope: (ModuleId, PackageId),
    fields: &'a [FieldInfo],
    vis: Vis,
    span: Span,
}

impl Synthesized<'_> {
    /// Add `init` or `copy`. A parameter of `copy` can always be omitted, so
    /// it has a placeholder default.
    fn register(&self, ctx: &mut SemaContext, operation: DefKind) -> DefId {
        let is_init = operation == DefKind::SynthesizedInit;
        let (name, kind) = if is_init {
            ("init", FuncKind::SynthesizedInit)
        } else {
            ("copy", FuncKind::SynthesizedCopy)
        };
        let id = ctx.def_gen.next_id();
        let params = self
            .fields
            .iter()
            .map(|f| ParamSig {
                default_expr: f.default_expr.clone().filter(|_| is_init),
                default_const: if is_init {
                    f.default_const.clone()
                } else {
                    Some(ConstValue::Void)
                },
                ..ParamSig::new(Some(f.name.clone()), f.name.clone(), f.ty.clone(), f.span)
            })
            .collect();
        let ret_ty = self.ty.clone();
        ctx.add_func(FuncSig {
            vis: self.vis,
            is_static: is_init,
            owner_def: Some(self.def),
            owner_ty: Some(self.ty.clone()),
            ..FuncSig::new(id, self.scope, kind, name, params, ret_ty, self.span)
        });
        ctx.set_name_span(id, ctx.name_span(self.def));
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect::collect_package;
    use crate::module_loader::{PackageInput, load_package};
    use finch_diagnostics::DiagnosticBag;
    use std::collections::BTreeMap;

    /// The tables of records have no fixed order. The ids must not depend on it.
    #[test]
    #[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
    fn generated_operations_take_their_ids_in_declaration_order() {
        let source: String = (0..12)
            .map(|n| format!("struct S{n} {{ let a: Int }}\nclass C{n} {{ let a: Int }}\n"))
            .collect();
        let mut bag = DiagnosticBag::new();
        let input = PackageInput::single_file("records.finch", source);
        let loaded = load_package(&input, crate::TargetEnv::host(), &mut bag);
        let mut ctx = SemaContext::new(&loaded);
        collect_package(&mut ctx, &loaded, &mut bag);
        assert!(!bag.has_errors(), "{:#?}", bag.diagnostics());

        let inits: BTreeMap<DefId, DefId> = ctx
            .funcs
            .values()
            .filter(|sig| sig.kind == FuncKind::SynthesizedInit)
            .filter(|sig| sig.module_id == ctx.root_module)
            .filter_map(|sig| Some((sig.def_id, sig.owner_def?)))
            .collect();
        let owners: Vec<String> = inits.values().map(|id| ctx.def_name(*id)).collect();
        let structs = (0..12).map(|n| format!("S{n}"));
        let expected: Vec<String> = structs.chain((0..12).map(|n| format!("C{n}"))).collect();
        assert_eq!(owners, expected);
    }
}
