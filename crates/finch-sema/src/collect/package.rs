//! The passes that collect the declarations of a package, in order.

use finch_diagnostics::DiagnosticBag;
use finch_syntax::ast::{DeclKind, TypeDeclKind};

use super::functions::{collect_free_func, collect_module_let};
use super::impls::{check_blanket_cycles, collect_impl, collect_impl_head};
use super::memberwise::synthesize_memberwise_ops;
use super::seed::attach_source_builtins;
use super::type_resolve::refuse_builtin_name;
use super::types::{
    check_repeated_methods, check_supertrait_cycles, collect_enum, collect_properties,
    collect_trait_head, collect_trait_methods, register_type_stub, validate_weak_fields,
};
use super::visibility::check_visibility_leaks;
use super::{DefKind, FunctionBodies, SemaContext, aliases, to_vis};
use crate::ids::ModuleId;
use crate::module_loader::LoadedPackage;

/// Collects all top-level declarations across all modules, resolves type signatures,
/// validates visibility leaks and inherent `impl` ownership, and computes synthesized
/// struct memberwise `init` and `copy` operations.
pub fn collect_package<'src>(
    ctx: &mut SemaContext,
    loaded: &'src LoadedPackage,
    bag: &mut DiagnosticBag,
) -> FunctionBodies<'src> {
    let mut bodies = FunctionBodies::default();
    // Pass 1: Register all nominal type, trait, and typealias names in every module.
    let order = ctx.topo_order.clone();
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        let scope = ctx.modules.get(&mid);
        let is_source_of = |owner| scope.is_some_and(|m| m.is_toolchain_source_of(owner));
        let declares_forms =
            mid == ModuleId::STD_COLLECTIONS || is_source_of(ModuleId::STD_COLLECTIONS);
        for file in &lm.files {
            for decl in &file.decls {
                let (name, vis, kind, params) = match &decl.kind {
                    DeclKind::Type(t) => {
                        let kind = match t.kind {
                            TypeDeclKind::Struct => DefKind::Struct,
                            TypeDeclKind::Class | TypeDeclKind::Actor => DefKind::Class,
                        };
                        (&t.name, t.vis, kind, &t.generics)
                    }
                    DeclKind::Enum(e) => (&e.name, e.vis, DefKind::Enum, &e.generics),
                    DeclKind::Trait(t) => (&t.name, t.vis, DefKind::Trait, &t.generics),
                    DeclKind::TypeAlias(t) => (&t.name, t.vis, DefKind::TypeAlias, &t.generics),
                    DeclKind::Import(import) => {
                        // The last part names the module in this one.
                        if let Some(name) = import.path.segments.last() {
                            refuse_builtin_name(name, bag);
                        }
                        continue;
                    }
                    _ => continue,
                };
                register_type_stub(
                    ctx,
                    (mid, lm.package_id),
                    name,
                    to_vis(vis),
                    kind,
                    params,
                    decl.span,
                    bag,
                );
                if declares_forms && kind == DefKind::Trait {
                    ctx.note_form_trait(mid, &name.name);
                }
            }
        }
    }

    ctx.separate_test_names();

    // Pass 2: Know the head of each trait. A signature can name an associated type of a trait that is declared later, for
    // example of a supertrait. So know the associated types of every trait first.
    // An alias of `any Clock` has to know whether `Clock` needs `Send`.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for decl in lm.files.iter().flat_map(|f| &f.decls) {
            if let DeclKind::Trait(t) = &decl.kind {
                ctx.look_from(decl.span, false);
                collect_trait_head(ctx, mid, lm.package_id, t, bag);
            }
        }
    }

    // Pass 2.1: Expand aliases in dependency order, including forward references.
    for &mid in &order {
        if let Some(lm) = loaded.modules.get(&mid) {
            aliases::collect(
                ctx,
                mid,
                lm.package_id,
                lm.files.iter().flat_map(|f| &f.decls),
                bag,
            );
        }
    }

    // For the same reason know what each `impl` block is for.
    let mut blocks = Vec::new();
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for decl in lm.files.iter().flat_map(|f| &f.decls) {
            if let DeclKind::Impl(imp) = &decl.kind {
                ctx.look_from(decl.span, false);
                blocks.push(collect_impl_head(ctx, mid, lm.package_id, imp, bag));
            }
        }
    }
    let mut blocks = blocks.into_iter();

    // Pass 3: Collect struct/class/enum/trait members & signatures.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                let is_test = matches!(&decl.kind, DeclKind::Func(f) if f.is_test());
                ctx.look_from(decl.span, is_test);
                match &decl.kind {
                    DeclKind::Type(t) => {
                        collect_properties(ctx, mid, lm.package_id, t, &mut bodies, bag)
                    }
                    DeclKind::Enum(e) => collect_enum(ctx, mid, lm.package_id, e, bag),
                    DeclKind::Trait(t) => {
                        collect_trait_methods(ctx, mid, lm.package_id, t, &mut bodies, bag)
                    }
                    _ => {}
                }
            }
        }
    }

    check_supertrait_cycles(ctx, bag);
    check_repeated_methods(ctx, bag);

    // Pass 4: Collect free functions, module lets, and the members of impl blocks.
    for &mid in &order {
        let Some(lm) = loaded.modules.get(&mid) else {
            continue;
        };
        for file in &lm.files {
            for decl in &file.decls {
                let is_test = matches!(&decl.kind, DeclKind::Func(f) if f.is_test());
                ctx.look_from(decl.span, is_test);
                match &decl.kind {
                    DeclKind::Func(f) => {
                        collect_free_func(ctx, mid, lm.package_id, f, &mut bodies, bag)
                    }
                    DeclKind::ModuleLet(ml) => collect_module_let(ctx, mid, lm.package_id, ml, bag),
                    DeclKind::Impl(imp) => {
                        if let Some(id) = blocks.next() {
                            collect_impl(ctx, id, imp, &mut bodies, bag);
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    check_blanket_cycles(ctx, bag);
    ctx.separate_test_names();

    // Pass 5: Validate `weak var` field types (must be optional class references)
    // and synthesize struct memberwise `init` + `copy` & class module-private `init`.
    validate_weak_fields(ctx, bag);
    synthesize_memberwise_ops(ctx);

    // Pass 6: Check public signatures do not leak module-private types,
    // and check for duplicate / overlapping callable keys in each module and inherent impl.
    check_visibility_leaks(ctx, bag);
    crate::resolve::check_callable_overlaps(ctx, bag);
    crate::constant_names::check(ctx, bag);

    attach_source_builtins(ctx, loaded);
    bodies
}
