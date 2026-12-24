//! Synthesized memberwise `init` and `copy` operations for structs and classes.

use super::*;

/// Computes synthesized memberwise `init` and `copy` for structs (and module-private
/// memberwise `init` for classes) following `guide/src/structs-and-classes.md`.
pub(super) fn synthesize_memberwise_ops(ctx: &mut SemaContext) {
    let struct_ids: Vec<DefId> = ctx.structs.keys().copied().collect();
    for sid in struct_ids {
        let s = ctx.structs[&sid].clone();
        if s.has_explicit_init
            || s.fields.iter().any(|f| {
                f.ty.is_noncopyable() || crate::noncopyable::noncopyable_payload(&f.ty).is_some()
            })
        {
            continue;
        }
        // Public iff:
        // 1. struct is `pub`
        // 2. every private stored field has a declaration default
        // 3. no explicit `init`
        let all_private_have_defaults = s
            .fields
            .iter()
            .filter(|f| !f.vis.is_pub())
            .all(|f| f.default_expr.is_some() || f.default_const.is_some());
        let syn_vis = if s.vis.is_pub() && all_private_have_defaults {
            Vis::Pub
        } else {
            Vis::Private
        };
        let public_field_indices: Vec<usize> = s
            .fields
            .iter()
            .filter(|f| f.vis.is_pub())
            .map(|f| f.index)
            .collect();

        let owner = Synthesized {
            def: sid,
            ty: Ty::Struct {
                def: sid,
                args: generic_args(&s.generics),
            },
            scope: (s.module_id, s.package_id),
            fields: &s.fields,
            vis: syn_vis,
            span: s.span,
        };
        let init_def = owner.register(ctx, DefKind::SynthesizedInit);
        let copy_def = owner.register(ctx, DefKind::SynthesizedCopy);

        if let Some(st) = ctx.structs.get_mut(&sid) {
            st.synthesized_ops = Some(SynthesizedStructOps {
                init_def,
                copy_def,
                vis: syn_vis,
                public_field_indices,
            });
        }
    }

    // Classes get a module-private synthesized memberwise `init` (if no explicit `init`) and NO `copy`.
    let class_ids: Vec<DefId> = ctx.classes.keys().copied().collect();
    for cid in class_ids {
        let c = ctx.classes[&cid].clone();
        if c.has_explicit_init {
            continue;
        }
        let owner = Synthesized {
            def: cid,
            ty: Ty::Class {
                def: cid,
                args: generic_args(&c.generics),
            },
            scope: (c.module_id, c.package_id),
            fields: &c.fields,
            vis: Vis::Private,
            span: c.span,
        };
        let init_def = owner.register(ctx, DefKind::SynthesizedInit);
        if let Some(cl) = ctx.classes.get_mut(&cid) {
            cl.synthesized_init = Some(init_def);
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
        let (module, package) = self.scope;
        ctx.register_def(id, module, package, name, self.vis, operation, self.span);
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
        ctx.funcs.insert(
            id,
            FuncSig {
                vis: self.vis,
                is_static: is_init,
                owner_def: Some(self.def),
                owner_ty: Some(self.ty.clone()),
                ..FuncSig::new(id, self.scope, kind, name, params, ret_ty, self.span)
            },
        );
        id
    }
}
