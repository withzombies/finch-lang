//! Bidirectional type inference, constant expression evaluator, expression/statement
//! checking, and HIR construction (`guide/src/basics.md`, `guide/src/enums-and-matching.md`, `guide/src/error-handling.md`,
//! `guide/src/structs-and-classes.md`, `guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, Suggestion, TextEdit};
use finch_syntax::ast::{
    self, AssignOp, AssignTarget, BinaryOp, Block, CallArg, Expr, ExprKind, IfCondition,
    OptionalMember, PatLiteral, Pattern, SelectorLabel, Stmt, StmtKind, StringPart, TypeExpr,
    UnaryOp,
};

use crate::assoc::WhereEnv;
use crate::collect::{
    ComputedPropInfo, ELEMENT_PARAM, FieldInfo, FuncSig, FunctionBodies, SemaContext, TypeParams,
    TypeScope, VALUE_PARAM, generic_args, resolve_type_expr,
};
use crate::definite_init::check_function_definite_init;
use crate::exhaustiveness::{check_irrefutable_pattern, check_match_exhaustiveness};
use crate::hints::{self, WithHint};
use crate::hir::{
    CallTarget, CaptureMode, FuncKind, HirAssignTarget, HirBlock, HirClass, HirClosureCapture,
    HirCondition, HirEnum, HirEnumCase, HirExpr, HirExprKind, HirField, HirFunction,
    HirGenericParam, HirImpl, HirLocal, HirMatchArm, HirModule, HirParam, HirPatLiteral,
    HirPattern, HirPatternKind, HirStmt, HirStmtKind, HirStringPart, HirStruct, HirTrait,
    HirTypeAlias, HirWherePredicate, NumericConversion, bind_generics,
};
use crate::ids::{
    CallableKey, ClosureId, DefId, LocalId, ModuleId, PackageId, TypeParamId, WellKnown,
};
use crate::resolve::{
    FreeCallResolution, LabelForm, LabelSlot, emit_label_form_mismatch, emit_label_mismatch,
    match_arguments, match_call_arguments, resolve_qualified_call, resolve_selector_in_list,
    resolve_unqualified_call,
};
use crate::traits::{
    TraitMethod, builtin_iterable_item, check_existential_object_safety, find_conformance,
    lookup_trait_method_on_ty, satisfies_trait,
};
use crate::ty::{BuiltinOwner, IntKind, TupleFieldTy, Ty};
use crate::type_bounds::Unmet;
use crate::visit::mutable::{visit_block, visit_expr};
use crate::visit::statement_diverges;

mod checks;
mod conditions;
mod constants;
mod function_values;
mod making;
mod or_patterns;
mod patterns;
pub(crate) mod properties;
mod results;
mod static_calls;
mod static_constants;
mod subscripts;
mod updating;
mod wrapping;

use constants::integer_literal;
use results::CallContext;
pub(crate) use results::enum_type;

/// Evaluates all constant expressions (module `let` constants, field defaults, parameter defaults)
/// and type-checks every function, method, initializer, and computed property, producing the
/// complete `BTreeMap<ModuleId, HirModule>`.
pub fn check_all_bodies(
    ctx: &mut SemaContext,
    bodies: &FunctionBodies<'_>,
    bag: &mut DiagnosticBag,
) -> BTreeMap<ModuleId, HirModule> {
    // Step 1: Check and evaluate module `let`s and the defaults of struct fields and parameters.
    let mut constants = constants::evaluate_all(ctx, bag);

    // Step 2: Pre-group declaration IDs by owning module once in O(|decls|)
    // instead of scanning every declaration map per module in O(|modules| * |decls|).
    let mut structs_by_mod: HashMap<ModuleId, Vec<DefId>> = HashMap::new();
    for s in ctx.structs.values() {
        structs_by_mod
            .entry(s.module_id)
            .or_default()
            .push(s.def_id);
    }
    let mut classes_by_mod: HashMap<ModuleId, Vec<DefId>> = HashMap::new();
    for c in ctx.classes.values() {
        classes_by_mod
            .entry(c.module_id)
            .or_default()
            .push(c.def_id);
    }
    let mut enums_by_mod: HashMap<ModuleId, Vec<DefId>> = HashMap::new();
    for e in ctx.enums.values() {
        enums_by_mod.entry(e.module_id).or_default().push(e.def_id);
    }
    let mut aliases_by_mod: HashMap<ModuleId, Vec<DefId>> = HashMap::new();
    for ta in ctx.type_aliases.values() {
        aliases_by_mod
            .entry(ta.module_id)
            .or_default()
            .push(ta.def_id);
    }
    let mut traits_by_mod: HashMap<ModuleId, Vec<DefId>> = HashMap::new();
    for t in ctx.traits.values() {
        traits_by_mod.entry(t.module_id).or_default().push(t.def_id);
    }
    let mut impls_by_mod: HashMap<ModuleId, Vec<DefId>> = HashMap::new();
    for imp in ctx.impls.values() {
        impls_by_mod
            .entry(imp.module_id)
            .or_default()
            .push(imp.def_id);
    }

    // Step 3: Build typed HIR for each user module in topological order.
    let order = ctx.topo_order.clone();
    let mut hir_modules = BTreeMap::new();

    for mid in order {
        ctx.show_tests();
        let Some(scope) = ctx.modules.get(&mid).cloned() else {
            continue;
        };
        let imports = scope.names(false).imports.clone();
        let test_files = ctx.test_files_of(&scope);

        let module_lets = constants.lets.remove(&mid).unwrap_or_default();

        // Check structs (including computed properties & field defaults)
        let mut structs = Vec::new();
        for s_id in structs_by_mod.remove(&mid).unwrap_or_default() {
            let Some(s) = ctx.structs.get(&s_id).cloned() else {
                continue;
            };
            let self_ty = Ty::Struct {
                def: s.def_id,
                args: generic_args(&s.generics),
            };
            let defaults = constants.fields.remove(&s.def_id).unwrap_or_default();
            let fields = s.fields.into_iter().zip(defaults);
            let fields = fields.map(|(f, default)| hir_field(f, default)).collect();
            let mut computed_props = Vec::new();
            for cp in s.computed_props {
                let sig = cp.getter_signature(
                    mid,
                    scope.package_id,
                    &self_ty,
                    (&s.generics, &s.where_predicates),
                );
                computed_props.push(check_callable(ctx, bodies, sig, None, bag));
            }
            structs.push(HirStruct {
                def_id: s.def_id,
                module_id: mid,
                name: s.name,
                vis: s.vis,
                generics: s.generics,
                where_predicates: s.where_predicates,
                fields,
                computed_props,
                synthesized_ops: s.synthesized_ops,
                has_explicit_init: s.has_explicit_init,
                span: s.span,
            });
        }

        // Check classes
        let mut classes = Vec::new();
        for c_id in classes_by_mod.remove(&mid).unwrap_or_default() {
            let Some(c) = ctx.classes.get(&c_id).cloned() else {
                continue;
            };
            let self_ty = Ty::Class {
                def: c.def_id,
                args: generic_args(&c.generics),
            };
            let fields =
                check_class_fields(ctx, mid, (&c.generics, &c.where_predicates), c.fields, bag);
            let mut computed_props = Vec::new();
            for cp in c.computed_props {
                let sig = cp.getter_signature(
                    mid,
                    scope.package_id,
                    &self_ty,
                    (&c.generics, &c.where_predicates),
                );
                computed_props.push(check_callable(ctx, bodies, sig, None, bag));
            }
            classes.push(HirClass {
                def_id: c.def_id,
                is_actor: c.is_actor,
                module_id: mid,
                name: c.name,
                vis: c.vis,
                generics: c.generics,
                where_predicates: c.where_predicates,
                fields,
                computed_props,
                synthesized_init: c.synthesized_init,
                has_explicit_init: c.has_explicit_init,
                span: c.span,
            });
        }

        // Enums
        let enums: Vec<HirEnum> = enums_by_mod
            .remove(&mid)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| ctx.enums.get(&id))
            .map(HirEnum::from)
            .collect();

        // Type aliases
        let type_aliases: Vec<HirTypeAlias> = aliases_by_mod
            .remove(&mid)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|id| ctx.type_aliases.get(&id))
            .map(|ta| HirTypeAlias {
                def_id: ta.def_id,
                module_id: mid,
                name: ta.name.clone(),
                vis: ta.vis,
                generics: ta.generics.clone(),
                target: ta.target.clone(),
                span: ta.span,
            })
            .collect();

        // Traits (including checking default method bodies ONCE against trait bounds!)
        let mut traits = Vec::new();
        for t_id in traits_by_mod.remove(&mid).unwrap_or_default() {
            let Some(t) = ctx.traits.get(&t_id).cloned() else {
                continue;
            };
            let mut methods = Vec::new();
            for &mdef in &t.methods {
                let hf = check_function_body(ctx, bodies, mdef, Some(t.def_id), bag);
                methods.push(hf);
            }
            traits.push(HirTrait {
                def_id: t.def_id,
                module_id: mid,
                name: t.name,
                vis: t.vis,
                generics: t.generics,
                supertraits: t.supertraits,
                assoc_types: t
                    .assoc_types
                    .into_iter()
                    .map(|a| crate::hir::HirAssocType {
                        def_id: a.def_id,
                        name: a.name,
                        bounds: a.bounds,
                        span: a.span,
                    })
                    .collect(),
                methods,
                span: t.span,
            });
        }

        // Impls (methods + inits)
        let mut impls = Vec::new();
        for imp_id in impls_by_mod.remove(&mid).unwrap_or_default() {
            let Some(imp) = ctx.impls.get(&imp_id).cloned() else {
                continue;
            };
            let mut methods = Vec::new();
            for &idef in &imp.inits {
                let hf = check_function_body(ctx, bodies, idef, None, bag);
                methods.push(hf);
            }
            for &mdef in &imp.methods {
                let hf = check_function_body(ctx, bodies, mdef, imp.trait_def, bag);
                methods.push(hf);
            }
            impls.push(HirImpl {
                def_id: imp.def_id,
                module_id: mid,
                generics: imp.generics,
                trait_def: imp.trait_def,
                target_ty: imp.target_ty,
                where_predicates: imp.where_predicates,
                methods,
                is_synthesized: imp.is_synthesized,
                span: imp.span,
            });
        }

        // Free functions (skip compiler-seeded intrinsics without Finch bodies)
        let mut functions = Vec::new();
        let mut fn_ids: Vec<DefId> = scope.funcs_by_base.values().flatten().copied().collect();
        fn_ids.extend_from_slice(&scope.test_cases);
        fn_ids.sort();
        fn_ids.dedup();
        for fdef in fn_ids {
            if fdef.raw() < WellKnown::FIRST_USER_DEF
                || ctx.funcs.get(&fdef).is_some_and(|f| !f.has_body)
            {
                continue;
            }
            functions.push(check_function_body(ctx, bodies, fdef, None, bag));
        }
        ctx.show_tests();

        let consulted: Vec<String> = ctx
            .modules
            .get(&mid)
            .map(|m| {
                let mut v: Vec<String> = m.consulted_prelude.iter().cloned().collect();
                v.sort();
                v
            })
            .unwrap_or_default();

        hir_modules.insert(
            mid,
            HirModule {
                id: mid,
                files: scope.files,
                package_id: scope.package_id,
                name: scope.name,
                imports,
                test_imports: scope.test_imports,
                test_files,
                import_uses: ctx.modules[&mid].import_references(),
                structs,
                classes,
                enums,
                traits,
                type_aliases,
                impls,
                functions,
                module_lets,
                consulted_prelude_names: consulted,
            },
        );
    }

    let classes = hir_modules.values().flat_map(|m| &m.classes);
    constants::classes::check(ctx, classes, bag);
    hir_modules
}

/// `value.member<T>(label: arg)` before its declaration is known.
#[derive(Clone, Copy)]
struct MemberCall<'a> {
    member: &'a ast::Ident,
    type_args: &'a [Ty],
    args: &'a [CallArg],
    labels: &'a [Option<String>],
    expected: Option<&'a Ty>,
    span: Span,
}

/// `Type`, `module.Type` or `Type<Int>` before a dot.
struct TypeReceiver<'a> {
    /// Without type arguments.
    base: &'a Expr,
    type_args: &'a [TypeExpr],
    /// As written, which can be an alias of `def`.
    requested: DefId,
    def: DefId,
    visible: bool,
}

/// The user already knows why there is no result.
struct Reported;

/// Keep type-qualified integer bounds distinct from contextual integer literals.
/// A local or module value called `Int` can still have an ordinary `max` field.
fn integer_limit(
    ctx: &mut SemaContext,
    mid: ModuleId,
    receiver: &Expr,
    field: &ast::Ident,
) -> Option<(IntKind, i128)> {
    if !matches!(field.name.as_str(), "min" | "max") {
        return None;
    }
    let scope = ctx.modules.get(&mid)?;
    let kind = match &receiver.kind {
        ExprKind::Ident(ident) => {
            let name = &ident.name;
            if scope.values.contains_key(name) || scope.imported_names.contains_key(name) {
                return None;
            }
            if let Some(id) = scope.types.get(name) {
                ctx.integer_alias(*id)?
            } else if let Some(kind) = IntKind::from_name(name) {
                kind
            } else {
                let id = ctx.lookup_imported_std_type(mid, name).ok()??;
                let kind = ctx.integer_alias(id)?;
                ctx.note_imported_type(mid, id, receiver.span);
                kind
            }
        }
        ExprKind::FieldAccess {
            receiver: base,
            field: alias,
        } => {
            let ExprKind::Ident(qualifier) = &base.kind else {
                return None;
            };
            let module = *scope.imported_names.get(&qualifier.name)?;
            let id = *ctx.modules.get(&module)?.types.get(&alias.name)?;
            let kind = ctx.integer_alias(id)?;
            if !ctx.type_aliases.get(&id)?.vis.is_pub() {
                return None;
            }
            ctx.note_import(mid, module, base.span);
            kind
        }
        _ => return None,
    };
    let (_, value) = kind
        .limits()
        .into_iter()
        .find(|(name, _)| *name == field.name)?;
    Some((kind, value))
}

struct FnChecker<'a> {
    ctx: &'a mut SemaContext,
    module_id: ModuleId,
    func_kind: FuncKind,
    where_env: WhereEnv,
    type_params: TypeParams,
    self_ty: Option<Ty>,
    in_trait: Option<DefId>,
    ret_ty: Ty,
    /// Earlier explicit returns still need the concrete type of this frame.
    pending_returns: bool,
    /// Stack of lexical scopes: name -> LocalId
    scopes: Vec<HashMap<String, LocalId>>,
    locals: Vec<HirLocal>,
    /// Depth of currently active closure captures (each entry collects captured outer locals)
    closure_capture_frames: Vec<(usize, Vec<HirClosureCapture>)>,
    next_infer: u32,
    /// Provisional result variables of enclosing optional calls.
    optional_hints: Vec<(Ty, Ty)>,
    next_closure: u32,
    in_loop: bool,
    /// The parameters of the innermost closure as its header writes them.
    closure_params: String,
    /// Nothing reads the value of the next block or expression.
    discards: bool,
    /// The body has a subscript of a library type, see [`updating`].
    has_library_subscripts: bool,
    /// Variables of an outer frame that a closure assigns.
    written_in_closures: HashSet<LocalId>,
    /// The expression is a default or a constant and no part of a closure, so
    /// an empty literal is a value and no call, see [`making`].
    is_default: bool,
    /// The `testing.Draw` that a test takes, outside of calls that get it.
    draw: Option<LocalId>,
    /// The body is the call that the compiler makes of a test that draws.
    is_drawing_case: bool,
    bag: &'a mut DiagnosticBag,
}

/// Check an expression outside a function.
fn check_standalone_expr(
    ctx: &mut SemaContext,
    mid: ModuleId,
    expr: &Expr,
    expected: Option<&Ty>,
    bag: &mut DiagnosticBag,
) -> HirExpr {
    ctx.look_from(expr.span, false);
    FnChecker::new(ctx, mid, bag).standalone(expr, expected)
}

/// The initializer of a `static let` can use `Self` and the parameters of
/// its `impl`.
fn check_binding(
    ctx: &mut SemaContext,
    id: DefId,
    init: &Expr,
    expected: Option<&Ty>,
    bag: &mut DiagnosticBag,
) -> HirExpr {
    let binding = &ctx.module_lets[&id];
    let (module, span) = (binding.module_id, binding.span);
    ctx.look_from(span, false);
    let binding = &ctx.module_lets[&id];
    let owner = binding
        .owner
        .and_then(|o| ctx.impls.get(&o.impl_id))
        .cloned();
    let Some(owner) = owner else {
        return check_standalone_expr(ctx, module, init, expected, bag);
    };
    let bounds = WhereEnv::build(
        ctx,
        &owner.generics,
        &owner.where_predicates,
        owner.span,
        bag,
    );
    let mut checker = FnChecker::new(ctx, module, bag);
    checker.where_env = bounds;
    checker.type_params = owner.generics.iter().collect();
    checker.self_ty = Some(owner.target_ty);
    checker.standalone(init, expected)
}

/// A default can rely on the bounds of the type or function that has it.
/// Another pass reports bounds that contradict each other.
fn check_default(
    ctx: &mut SemaContext,
    module: ModuleId,
    (generics, conditions): (&[HirGenericParam], &[HirWherePredicate]),
    (default, ty): (&Expr, &Ty),
    bag: &mut DiagnosticBag,
) -> HirExpr {
    ctx.look_from(default.span, false);
    let mut reported = DiagnosticBag::new();
    let bounds = WhereEnv::build(ctx, generics, conditions, default.span, &mut reported);
    let mut checker = FnChecker::new(ctx, module, bag);
    checker.where_env = bounds;
    checker.type_params = generics.iter().collect();
    checker.standalone(default, Some(ty))
}

/// The default of a class field runs for each new object, so any expression
/// is allowed. Those of structs are constants and were checked with them.
fn check_class_fields(
    ctx: &mut SemaContext,
    mid: ModuleId,
    bounds: (&[HirGenericParam], &[HirWherePredicate]),
    fields: Vec<FieldInfo>,
    bag: &mut DiagnosticBag,
) -> Vec<HirField> {
    fields
        .into_iter()
        .map(|f| {
            let default_expr = f
                .default_expr
                .as_ref()
                .map(|e| check_default(ctx, mid, bounds, (e, &f.ty), bag));
            if f.ty.is_noncopyable()
                && let Some(default) = &default_expr
                && !crate::noncopyable::fresh_storage(default)
            {
                bag.emit(
                    Diagnostic::error(format!(
                        "cannot copy storage into the default of field `{}`",
                        f.name
                    ))
                    .with_code("E0442")
                    .with_primary_label(default.span, "this field must have its own storage")
                    .with_help(
                        "construct fresh storage here, or move an owned local at initialization",
                    ),
                );
            }
            hir_field(f, default_expr)
        })
        .collect()
}

fn hir_field(f: FieldInfo, default_expr: Option<HirExpr>) -> HirField {
    HirField {
        index: f.index,
        name: f.name,
        vis: f.vis,
        is_var: f.is_var,
        is_weak: f.is_weak,
        ty: f.ty,
        has_default: f.default_expr.is_some() || f.default_const.is_some(),
        default_const: f.default_const,
        default_expr,
        span: f.span,
    }
}

fn check_function_body(
    ctx: &mut SemaContext,
    bodies: &FunctionBodies<'_>,
    fdef: DefId,
    in_trait: Option<DefId>,
    bag: &mut DiagnosticBag,
) -> HirFunction {
    let sig = ctx.funcs[&fdef].clone();
    check_callable(ctx, bodies, sig, in_trait, bag)
}

fn check_callable(
    ctx: &mut SemaContext,
    bodies: &FunctionBodies<'_>,
    sig: FuncSig,
    in_trait: Option<DefId>,
    bag: &mut DiagnosticBag,
) -> HirFunction {
    ctx.look_from(sig.span, sig.is_test);
    let where_env = WhereEnv::for_signature(ctx, &sig, bag);
    let type_params = sig
        .outer_generics(ctx)
        .iter()
        .chain(&sig.generics)
        .collect();

    let mut checker = FnChecker::new(ctx, sig.module_id, bag);
    checker.func_kind = sig.kind;
    checker.where_env = where_env;
    checker.type_params = type_params;
    checker.self_ty = sig.owner_ty.clone();
    checker.in_trait = in_trait;
    checker.is_drawing_case = sig.is_drawing_case();
    if sig.kind != FuncKind::Init {
        checker.ret_ty = sig.ret_ty.clone();
    }

    if !sig.is_static && sig.kind != FuncKind::Init {
        checker.check_actor_reply(&sig.ret_ty, sig.span);
    }

    // Bind `self` for instance methods & initializers.
    if let Some(st) = &sig.owner_ty
        && (!sig.is_static || sig.kind == FuncKind::Init)
    {
        let local = checker.declare("self", st.clone(), sig.span);
        local.is_self = true;
        local.is_var = sig.kind == FuncKind::Init;
    }

    // Bind parameters.
    let mut hir_params = Vec::with_capacity(sig.params.len());
    for p in &sig.params {
        let local = checker.declare(&p.int_name, p.ty.clone(), p.span);
        local.is_param = true;
        local.is_sending = p.is_sending;
        hir_params.push(HirParam {
            local_id: local.id,
            ext_label: p.ext_label.clone(),
            int_name: p.int_name.clone(),
            ty: p.ty.clone(),
            is_sending: p.is_sending,
            move_origin: None,
            is_variadic: p.is_variadic,
            has_default: p.default_expr.is_some() || p.default_const.is_some(),
            default_const: p.default_const.clone(),
            span: p.span,
        });
    }

    if sig.is_test {
        let draw = hir_params.iter().find(|p| checker.ctx.is_draw(&p.ty));
        checker.draw = draw.map(|p| p.local_id);
    }

    // Check body if present.
    let mut written = None;
    let body = bodies.get(sig.def_id).map(|blk| {
        let expected_ret = if sig.kind == FuncKind::Init || sig.ret_ty == Ty::Void {
            checker.discards = true;
            None
        } else {
            Some(sig.ret_ty.clone())
        };
        let mut checked = checker.check_block(blk, expected_ret.as_ref());
        // The final expression supplies the return value on fallthrough.
        if let Some(tail) = &checked.tail_expr
            && sig.kind != FuncKind::Init
            && sig.ret_ty != Ty::Void
            && !sig.ret_ty.is_error()
            && !tail.ty.is_error()
            && !tail.ty.is_never()
        {
            checker.check_body_fits(&sig.ret_ty, &checked);
        }
        checker.expand_subscripts(|expand| {
            written = Some(checked.clone());
            visit_block(&mut checked, expand);
        });
        checked
    });

    let mut hf = HirFunction {
        def_id: sig.def_id,
        module_id: sig.module_id,
        kind: sig.kind,
        name: sig.name,
        callable_key: sig.callable_key,
        vis: sig.vis,
        is_test: sig.is_test,
        test_options: sig.test_options.clone(),
        is_static: sig.is_static,
        owner_ty: sig.owner_ty,
        trait_def: sig.trait_def,
        generics: sig.generics,
        where_predicates: sig.where_predicates,
        params: hir_params,
        ret_ty: sig.ret_ty,
        locals: checker.locals,
        body,
        written,
        span: sig.span,
    };

    crate::type_bounds::check_function(checker.ctx, &hf, &checker.where_env, checker.bag);
    check_function_definite_init(ctx, &hf, bag).apply(&mut hf);
    hf
}

impl<'a> FnChecker<'a> {
    /// A body outside any function or type.
    fn new(ctx: &'a mut SemaContext, module_id: ModuleId, bag: &'a mut DiagnosticBag) -> Self {
        Self {
            ctx,
            module_id,
            func_kind: FuncKind::Free,
            where_env: WhereEnv::default(),
            type_params: TypeParams::default(),
            self_ty: None,
            in_trait: None,
            ret_ty: Ty::Void,
            pending_returns: false,
            scopes: vec![HashMap::new()],
            locals: Vec::new(),
            closure_capture_frames: Vec::new(),
            next_infer: 1,
            optional_hints: Vec::new(),
            next_closure: 0,
            in_loop: false,
            closure_params: String::new(),
            discards: false,
            has_library_subscripts: false,
            written_in_closures: HashSet::new(),
            is_default: false,
            draw: None,
            is_drawing_case: false,
            bag,
        }
    }

    fn standalone(mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        self.is_default = true;
        let value = self.check_expr(expr, expected);
        let mut value = self.convert_function(value, expected);
        if let Some(ty) = expected {
            self.check_fits(ty, &value, expr.span, "initializer");
        }
        self.expand_subscripts(|expand| visit_expr(&mut value, expand));
        value
    }

    fn check_actor_reply(&mut self, ty: &Ty, span: Span) {
        if !self
            .self_ty
            .as_ref()
            .is_some_and(|ty| self.ctx.is_actor(ty))
        {
            return;
        }
        if ty.is_noncopyable() {
            self.bag.emit(crate::noncopyable::storage_error(
                self.ctx,
                ty,
                span,
                "an actor reply",
            ));
        } else if !crate::traits::is_ty_send(self.ctx, ty, &self.where_env) {
            self.bag.emit(
                Diagnostic::error(format!(
                    "actor reply `{}` must conform to `Send`",
                    self.ctx.display_ty(ty)
                ))
                .with_code("E0416")
                .with_primary_label(span, "reply could expose private actor state")
                .with_help("return a shareable snapshot or the actor reference"),
            );
        }
    }

    fn check_actor_field(&mut self, receiver: &HirExpr, field: &str, span: Span) {
        if !matches!(receiver.kind, HirExprKind::Local(id) if self.locals.get(id.index()).is_some_and(|l| l.is_self))
        {
            self.bag.emit(
                Diagnostic::error(format!("stored field `{field}` is isolated to its actor"))
                    .with_code("E0415")
                    .with_primary_label(span, "only the actor can access this field through `self`")
                    .with_help("call an actor method to read or update its state"),
            );
        }
    }

    fn resolve_type(&mut self, ty: &ast::TypeExpr) -> Ty {
        let scope = TypeScope {
            module: self.module_id,
            params: &self.type_params,
            self_ty: self.self_ty.as_ref(),
            in_trait: self.in_trait,
        };
        resolve_type_expr(self.ctx, scope, ty, self.bag)
    }

    fn resolve_types(&mut self, types: &[ast::TypeExpr]) -> Vec<Ty> {
        types.iter().map(|ty| self.resolve_type(ty)).collect()
    }

    /// Add an immutable local that is not in any scope yet.
    fn add_local(&mut self, name: &str, ty: Ty, span: Span) -> LocalId {
        let id = LocalId::new(self.locals.len() as u32);
        self.locals.push(HirLocal {
            id,
            is_temporary: false,
            name: name.to_string(),
            ty,
            is_var: false,
            is_param: false,
            is_self: false,
            is_sending: false,
            is_par_let: false,
            par_let_propagates: false,
            needs_mutable_box: false,
            cell_rebindings: None,
            first_stores: Vec::new(),
            span,
        });
        id
    }

    /// Declare a local in the current scope.
    fn declare(&mut self, name: &str, ty: Ty, span: Span) -> &mut HirLocal {
        let id = self.add_local(name, ty, span);
        self.bind_local(name, id);
        &mut self.locals[id.index()]
    }

    fn bind_local(&mut self, name: &str, id: LocalId) {
        if let Some(scope) = self.scopes.last_mut() {
            scope.insert(name.to_string(), id);
        }
    }

    fn lookup_local(&self, name: &str) -> Option<LocalId> {
        for scope in self.scopes.iter().rev() {
            if let Some(&id) = scope.get(name) {
                return Some(id);
            }
        }
        None
    }

    fn record_capture(&mut self, loc: LocalId, is_mutated: bool, is_consumed: bool, span: Span) {
        let local_info = self.locals[loc.index()].clone();
        for (start_idx, captures) in &mut self.closure_capture_frames {
            if loc.index() < *start_idx {
                if is_mutated {
                    self.written_in_closures.insert(loc);
                }
                if let Some(existing) = captures.iter_mut().find(|c| c.local == loc) {
                    existing.is_mutated |= is_mutated;
                    existing.is_consumed |= is_consumed;
                } else {
                    let mode = if local_info.is_par_let {
                        CaptureMode::LazyParLetJoin { par_local: loc }
                    } else if is_mutated {
                        CaptureMode::SharedMutableBox
                    } else {
                        CaptureMode::ByValueSnapshot
                    };
                    captures.push(HirClosureCapture {
                        local: loc,
                        name: local_info.name.clone(),
                        ty: local_info.ty.clone(),
                        mode,
                        is_mutated,
                        is_consumed,
                        transfer_aliases: None,
                        span,
                    });
                }
            }
        }
    }

    fn fresh_infer(&mut self) -> Ty {
        let id = self.next_infer;
        self.next_infer += 1;
        Ty::Infer(id)
    }
}

mod assignment;
mod calls;
mod closures;
mod constructors;
mod expr;
mod methods;
mod stmt;

use calls::is_absent_literal;
use methods::{array_operand_error, presence_test, supports_operator};

/// Expressions such as `.ok(1)` and `nil` have no type of their own. Even if
/// their value is ignored, a neighboring branch must supply the type.
fn needs_context(expr: &Expr) -> bool {
    let tail = |block: &Block| match block.stmts.last().map(|stmt| &stmt.kind) {
        Some(StmtKind::Expr { expr, .. }) => needs_context(expr),
        _ => false,
    };
    match &expr.kind {
        ExprKind::ImplicitMember(_) | ExprKind::NilLit => true,
        ExprKind::Call { callee, .. } => matches!(callee.kind, ExprKind::ImplicitMember(_)),
        ExprKind::Grouped(inner) => needs_context(inner),
        ExprKind::Block(block) => tail(block),
        ExprKind::Closure { params, body, .. } => params.is_empty() && tail(body),
        _ => false,
    }
}

/// Keep the effects of a branch whose value nothing reads.
fn ignore_block(block: &mut HirBlock) {
    if let Some(value) = block.tail_expr.take() {
        let span = value.span;
        let kind = HirStmtKind::Expr(*value);
        block.stmts.push(HirStmt { kind, span });
    }
    if !block.ty.is_never() {
        block.ty = Ty::Void;
    }
}

fn ignore_value(value: &mut HirExpr) {
    if matches!(value.ty, Ty::Void | Ty::Never | Ty::Error) {
        return;
    }
    if let HirExprKind::Block(block) = &mut value.kind {
        ignore_block(block);
        value.ty = Ty::Void;
        return;
    }
    let span = value.span;
    let inner = std::mem::replace(value, HirExpr::error(span));
    let block = HirBlock {
        stmts: vec![HirStmt {
            kind: HirStmtKind::Expr(inner),
            span,
        }],
        tail_expr: None,
        ty: Ty::Void,
        span,
    };
    value.kind = HirExprKind::Block(block);
    value.ty = Ty::Void;
}

fn mentions_unbound_param(ty: &Ty, generics: &[crate::hir::HirGenericParam]) -> bool {
    if generics.is_empty() {
        return false;
    }
    ty.find_component(|t| matches!(t, Ty::Param { id, .. } if generics.iter().any(|g| g.id == *id)))
        .is_some()
}

fn ty_matches_with_infer(expected: &Ty, actual: &Ty) -> bool {
    match (expected, actual) {
        (Ty::Error | Ty::Infer(_), _) | (_, Ty::Error | Ty::Never) => true,
        _ if expected.function_is_send() != actual.function_is_send() => false,
        _ => expected
            .all_parts(actual, &mut ty_matches_with_infer)
            .unwrap_or_else(|| expected == actual),
    }
}
