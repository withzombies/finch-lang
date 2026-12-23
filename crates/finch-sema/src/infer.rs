//! Bidirectional type inference, constant expression evaluator, expression/statement
//! checking, and HIR construction (`guide/src/basics.md`, `guide/src/enums-and-matching.md`, `guide/src/error-handling.md`,
//! `guide/src/structs-and-classes.md`, `guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).

use std::collections::{BTreeMap, BTreeSet, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, TextEdit};
use finch_syntax::ast::{
    self, AssignTarget, BinaryOp, Block, CallArg, Expr, ExprKind, IfCondition, OptionalMember,
    PatLiteral, Pattern, PatternKind, SelectorLabel, Stmt, StmtKind, StringPart, TypeExpr, UnaryOp,
};

use crate::assoc::WhereEnv;
use crate::collect::{
    ComputedPropInfo, FieldInfo, FuncSig, FunctionBodies, SemaContext, TypeParams, TypeScope,
    generic_args, resolve_type_expr,
};
use crate::definite_init::{check_function_definite_init, statement_diverges};
use crate::exhaustiveness::check_match_exhaustiveness;
use crate::hints::{self, WithHint};
use crate::hir::{
    CallTarget, CaptureMode, FuncKind, HirAssignTarget, HirBlock, HirClass, HirClosureCapture,
    HirCondition, HirEnum, HirEnumCase, HirExpr, HirExprKind, HirField, HirFunction, HirImpl,
    HirLocal, HirMatchArm, HirModule, HirParam, HirPatLiteral, HirPattern, HirPatternKind, HirStmt,
    HirStmtKind, HirStringPart, HirStruct, HirTrait, HirTypeAlias, NumericConversion,
    bind_generics,
};
use crate::ids::{
    CallableKey, ClosureId, DefId, LocalId, ModuleId, PackageId, TypeParamId, WellKnown,
};
use crate::resolve::{
    FreeCallResolution, LabelSlot, emit_label_mismatch, match_arguments, match_call_arguments,
    resolve_qualified_call, resolve_selector_in_list, resolve_unqualified_call,
};
use crate::traits::{
    TraitMethod, builtin_iterable_item, check_existential_object_safety, find_conformance,
    lookup_trait_method_on_ty, satisfies_trait,
};
use crate::ty::{IntKind, TupleFieldTy, Ty};

mod conditions;
mod constants;
mod function_values;
mod or_patterns;
mod patterns;
mod properties;
mod results;
mod static_calls;
mod static_constants;
mod wrapping;

use constants::integer_literal;
use results::CallContext;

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

    // Step 2: Build typed HIR for each user module in topological order.
    let order = ctx.topo_order.clone();
    let mut hir_modules = BTreeMap::new();

    for mid in order {
        let Some(scope) = ctx.modules.get(&mid).cloned() else {
            continue;
        };

        let module_lets = constants.lets.remove(&mid).unwrap_or_default();

        // Check structs (including computed properties & field defaults)
        let mut structs = Vec::new();
        let owned = ctx.structs.values().filter(|s| s.module_id == mid);
        for s in owned.cloned().collect::<Vec<_>>() {
            let self_ty = Ty::Struct {
                def: s.def_id,
                args: generic_args(&s.generics),
            };
            let defaults = constants.fields.remove(&s.def_id).unwrap_or_default();
            let fields = s.fields.into_iter().zip(defaults);
            let fields = fields.map(|(f, default)| hir_field(f, default)).collect();
            let mut computed_props = Vec::new();
            for cp in s.computed_props {
                let sig = cp.getter_signature(mid, scope.package_id, &self_ty, &s.generics);
                computed_props.push(check_callable(ctx, bodies, sig, None, bag));
            }
            structs.push(HirStruct {
                def_id: s.def_id,
                module_id: mid,
                name: s.name,
                vis: s.vis,
                generics: s.generics,
                fields,
                computed_props,
                synthesized_ops: s.synthesized_ops,
                has_explicit_init: s.has_explicit_init,
                span: s.span,
            });
        }

        // Check classes
        let mut classes = Vec::new();
        let owned = ctx.classes.values().filter(|c| c.module_id == mid);
        for c in owned.cloned().collect::<Vec<_>>() {
            let self_ty = Ty::Class {
                def: c.def_id,
                args: generic_args(&c.generics),
            };
            let fields = check_class_fields(ctx, mid, c.fields, bag);
            let mut computed_props = Vec::new();
            for cp in c.computed_props {
                let sig = cp.getter_signature(mid, scope.package_id, &self_ty, &c.generics);
                computed_props.push(check_callable(ctx, bodies, sig, None, bag));
            }
            classes.push(HirClass {
                def_id: c.def_id,
                is_actor: c.is_actor,
                module_id: mid,
                name: c.name,
                vis: c.vis,
                generics: c.generics,
                fields,
                computed_props,
                synthesized_init: c.synthesized_init,
                has_explicit_init: c.has_explicit_init,
                span: c.span,
            });
        }

        // Enums
        let enums: Vec<HirEnum> = ctx
            .enums
            .values()
            .filter(|e| e.module_id == mid)
            .map(HirEnum::from)
            .collect();

        // Type aliases
        let type_aliases: Vec<HirTypeAlias> = ctx
            .type_aliases
            .values()
            .filter(|ta| ta.module_id == mid)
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
        let owned = ctx.traits.values().filter(|t| t.module_id == mid);
        for t in owned.cloned().collect::<Vec<_>>() {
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
        let owned = ctx.impls.values().filter(|i| i.module_id == mid);
        for imp in owned.cloned().collect::<Vec<_>>() {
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
        // Resolve ordinary functions first. Temporarily extend this module's
        // lookup tables only for test bodies, so other declarations and the
        // exported HIR keep exactly their production dependencies.
        let (tests, ordinary): (Vec<_>, Vec<_>) = fn_ids
            .into_iter()
            .partition(|id| ctx.funcs.get(id).is_some_and(|f| f.is_test));
        for fdef in ordinary {
            if fdef.raw() < WellKnown::FIRST_USER_DEF
                || ctx.funcs.get(&fdef).is_some_and(|f| !f.has_body)
            {
                continue;
            }
            functions.push(check_function_body(ctx, bodies, fdef, None, bag));
        }
        if !tests.is_empty() {
            if let Some(m) = ctx.modules.get_mut(&mid) {
                m.imports.extend_from_slice(&scope.test_imports);
                m.imported_names.extend(scope.test_imported_names);
            }
            for fdef in tests {
                functions.push(check_function_body(ctx, bodies, fdef, None, bag));
            }
            if let Some(m) = ctx.modules.get_mut(&mid) {
                m.imports.truncate(scope.imports.len());
                m.imported_names = scope.imported_names;
            }
            functions.sort_by_key(|f| f.def_id);
        }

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
                imports: scope.imports,
                test_imports: scope.test_imports,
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
    let module = binding.module_id;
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

/// The default of a class field runs for each new object, so any expression
/// is allowed. Those of structs are constants and were checked with them.
fn check_class_fields(
    ctx: &mut SemaContext,
    mid: ModuleId,
    fields: Vec<FieldInfo>,
    bag: &mut DiagnosticBag,
) -> Vec<HirField> {
    fields
        .into_iter()
        .map(|f| {
            let default_expr = f
                .default_expr
                .as_ref()
                .map(|e| check_standalone_expr(ctx, mid, e, Some(&f.ty), bag));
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
        has_default: f.default_expr.is_some(),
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

    // Check body if present.
    let body = bodies.get(sig.def_id).map(|blk| {
        let expected_ret = if sig.kind == FuncKind::Init || sig.ret_ty == Ty::Void {
            checker.discards = true;
            None
        } else {
            Some(sig.ret_ty.clone())
        };
        let checked = checker.check_block(blk, expected_ret.as_ref());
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
        is_static: sig.is_static,
        owner_ty: sig.owner_ty,
        trait_def: sig.trait_def,
        generics: sig.generics,
        where_predicates: sig.where_predicates,
        params: hir_params,
        ret_ty: sig.ret_ty,
        ret_sending: sig.ret_sending,
        locals: checker.locals,
        body,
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
            bag,
        }
    }

    fn standalone(mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        let value = self.check_expr(expr, expected);
        let value = self.convert_function(value, expected);
        if let Some(ty) = expected {
            self.check_fits(ty, &value, expr.span, "initializer");
        }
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
        resolve_type_expr(self.ctx, scope, ty, self.bag).0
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

    /// Loop bodies and similar blocks run only for their effects.
    fn check_discarded_block(&mut self, block: &Block) -> HirBlock {
        self.discards = true;
        self.check_block(block, None)
    }

    fn check_block(&mut self, blk: &Block, expected: Option<&Ty>) -> HirBlock {
        let discards = std::mem::take(&mut self.discards);
        self.scopes.push(HashMap::new());
        let mut stmts = Vec::new();
        let mut tail_expr = None;
        // A value-producing block can perform work before its result. Do
        // not turn the last statement of a loop or Void body into a return.
        let takes_value = blk.stmts.len() == 1 || expected.is_some_and(|ty| *ty != Ty::Void);

        for (idx, stmt) in blk.stmts.iter().enumerate() {
            let is_last = idx + 1 == blk.stmts.len();
            if is_last
                && takes_value
                && let StmtKind::Expr {
                    expr,
                    has_semi: false,
                } = &stmt.kind
                && !matches!(
                    expr.kind,
                    ExprKind::If {
                        else_branch: None,
                        ..
                    }
                )
            {
                self.discards = discards;
                let e = self.check_value(expr, expected);
                tail_expr = Some(Box::new(e));
                break;
            }
            if let Some(hs) = self.check_stmt(stmt) {
                stmts.push(hs);
            }
        }

        self.scopes.pop();
        // Only paths reaching the end of a block supply a value at a join.
        let ty = match &tail_expr {
            Some(tail) => tail.ty.clone(),
            None if stmts.iter().any(statement_diverges) => Ty::Never,
            None => Ty::Void,
        };
        HirBlock {
            stmts,
            tail_expr,
            ty,
            span: blk.span,
        }
    }

    fn check_stmt(&mut self, stmt: &Stmt) -> Option<HirStmt> {
        let kind = match &stmt.kind {
            StmtKind::Let { pattern, ty, init } => {
                let (pattern, init) = self.check_binding("let", pattern, ty, init, stmt.span);
                HirStmtKind::Let { pattern, init }
            }
            StmtKind::Var { pattern, ty, init } => {
                let (pattern, init) = self.check_binding("var", pattern, ty, init, stmt.span);
                HirStmtKind::Var { pattern, init }
            }
            StmtKind::ParLet {
                name,
                ty,
                init,
                propagates,
                propagate_span,
            } => {
                let ann_ty = ty.as_ref().map(|te| self.resolve_type(te));
                let expected_init = if *propagates {
                    let enclosing_err = self.propagation_error().unwrap_or(Ty::Error);
                    ann_ty
                        .as_ref()
                        .map(|ok| Ty::result(ok.clone(), enclosing_err.clone()))
                        .or_else(|| {
                            if !enclosing_err.is_error() {
                                Some(Ty::result(self.fresh_infer(), enclosing_err))
                            } else {
                                None
                            }
                        })
                } else {
                    ann_ty.clone()
                };

                let hir_init = self.check_value(init, expected_init.as_ref());
                let bind_ty = if *propagates {
                    self.check_propagate_result(&hir_init.ty, propagate_span.unwrap_or(stmt.span))
                } else {
                    hir_init.ty.clone()
                };

                if let Some(a) = &ann_ty {
                    self.check_assignable(a, &bind_ty, init.span, "`par let` binding");
                }
                let final_ty = ann_ty.unwrap_or(bind_ty);
                let local = self.declare(&name.name, final_ty, name.span);
                local.is_par_let = true;
                local.par_let_propagates = *propagates;
                let loc = local.id;
                HirStmtKind::ParLet {
                    local: loc,
                    init: hir_init,
                    propagates: *propagates,
                    propagate_span: *propagate_span,
                }
            }
            StmtKind::Assign { target, op, value } => {
                let before = self.bag.diagnostics().len();
                let (hir_target, target_ty) = self.check_assign_target(target);
                let expected_val = if matches!(target_ty, Ty::Error | Ty::Infer(_)) {
                    None
                } else {
                    Some(&target_ty)
                };
                let hir_val = self.check_value(value, expected_val);
                if !target_ty.is_error()
                    && !hir_val.ty.is_error()
                    && !self.invalid_array_operands(&target_ty, before)
                {
                    if let Some(binary) = op.binary()
                        && let Some(error) = self.compound_assignment_error(
                            binary,
                            &hir_target,
                            &target_ty,
                            &hir_val.ty,
                            stmt.span,
                        )
                    {
                        self.bag.emit(error);
                    } else {
                        self.check_fits(&target_ty, &hir_val, value.span, "assignment");
                    }
                }
                HirStmtKind::Assign {
                    target: hir_target,
                    op: *op,
                    value: hir_val,
                }
            }
            StmtKind::Return(opt_expr) => {
                let expected = if self.ret_ty == Ty::Void {
                    None
                } else {
                    Some(self.ret_ty.clone())
                };
                let hir_expr = opt_expr.as_ref().map(|e| {
                    let value = self.check_expr(e, expected.as_ref());
                    self.convert_function(value, expected.as_ref())
                });
                match (&hir_expr, &self.ret_ty) {
                    // A bare return constrains a fresh result exactly as
                    // `return ()` does. A known wrapper such as Result<T, E>
                    // still needs a value, even while its payload is unknown.
                    (None, Ty::Infer(_)) => self.ret_ty = Ty::Void,
                    (None, ty) if ty.contains_infer() => {
                        self.bag.emit(
                            Diagnostic::error("missing return value in closure")
                                .with_code("E0332")
                                .with_primary_label(
                                    stmt.span,
                                    "a bare return requires a `Void` result",
                                ),
                        );
                    }
                    (None, ty) if *ty != Ty::Void && !ty.is_error() && !ty.is_never() => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "missing return value of type `{}`",
                                self.ctx.display_ty(ty)
                            ))
                            .with_code("E0332")
                            .with_primary_label(
                                stmt.span,
                                format!("expected `{}`", self.ctx.display_ty(ty)),
                            ),
                        );
                    }
                    (Some(e), ty) if *ty == Ty::Void && e.ty != Ty::Void && !e.ty.is_error() => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "unexpected return value of type `{}` in `Void` function",
                                self.ctx.display_ty(&e.ty)
                            ))
                            .with_code("E0332")
                            .with_primary_label(e.span, "function returns `Void`"),
                        );
                    }
                    (Some(e), ty) if !ty.is_error() && !e.ty.is_error() && !e.ty.is_never() => {
                        let expected_ty = ty.clone();
                        self.check_fits(&expected_ty, e, e.span, "return value");
                        // In an inferred closure the first complete return also
                        // supplies the context for later returns on other paths.
                        if self.ret_ty.contains_infer() {
                            self.pending_returns |= e.ty.contains_infer();
                            results::refine(&mut self.ret_ty, &e.ty);
                        }
                    }
                    _ => {}
                }
                HirStmtKind::Return(hir_expr)
            }
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                // Each condition sees earlier bindings. The failure path sees
                // only the outer names, even if a later condition failed.
                self.scopes.push(HashMap::new());
                let hir_conds = self.check_conditions(conditions);
                let bindings = self.scopes.pop();

                let hir_else = self.check_discarded_block(else_body);
                if let (Some(outer), Some(bindings)) = (self.scopes.last_mut(), bindings) {
                    outer.extend(bindings);
                }

                HirStmtKind::Guard {
                    conditions: hir_conds,
                    else_body: hir_else,
                }
            }
            StmtKind::While { conditions, body } => {
                self.scopes.push(HashMap::new());
                let hir_conds = self.check_conditions(conditions);
                let prev_loop = self.in_loop;
                self.in_loop = true;
                let hir_body = self.check_discarded_block(body);
                self.in_loop = prev_loop;
                self.scopes.pop();
                HirStmtKind::While {
                    conditions: hir_conds,
                    body: hir_body,
                }
            }
            StmtKind::For {
                pattern,
                iterable,
                body,
            } => {
                let hir_iter = self.check_expr(iterable, None);
                // `for` is the ONLY construct that implicitly supplies a traversal `Scope`
                // to `Iterable.cursor(in:)` (`guide/src/stdlib/prelude.md#iterable-and-cursor`).
                let (conf_id, cursor_ty, item_ty) =
                    self.resolve_for_iterable(&hir_iter.ty, iterable.span);
                self.scopes.push(HashMap::new());
                let hir_pat = self.check_pattern(pattern, &item_ty, false);
                let prev_loop = self.in_loop;
                self.in_loop = true;
                let hir_body = self.check_discarded_block(body);
                self.in_loop = prev_loop;
                self.scopes.pop();
                HirStmtKind::For {
                    pattern: hir_pat,
                    iterable: Box::new(hir_iter),
                    iterable_conformance: conf_id,
                    cursor_ty,
                    item_ty,
                    body: hir_body,
                }
            }
            StmtKind::Break => {
                if !self.in_loop {
                    self.bag.emit(
                        Diagnostic::error("`break` is only allowed inside a loop")
                            .with_code("E0333")
                            .with_primary_label(stmt.span, "outside of any loop"),
                    );
                }
                HirStmtKind::Break
            }
            StmtKind::Continue => {
                if !self.in_loop {
                    self.bag.emit(
                        Diagnostic::error("`continue` is only allowed inside a loop")
                            .with_code("E0333")
                            .with_primary_label(stmt.span, "outside of any loop"),
                    );
                }
                HirStmtKind::Continue
            }
            StmtKind::Expr { expr, .. } => {
                self.discards = true;
                let he = self.check_expr(expr, None);
                HirStmtKind::Expr(he)
            }
            StmtKind::Decl(decl) => {
                // The parser has reported it. A use of the name is not a
                // second error, and it must not find another declaration.
                if let Some(name) = decl.kind.name() {
                    self.declare(&name.name, Ty::Error, name.span);
                }
                return None;
            }
            StmtKind::Error => return None,
        };

        Some(HirStmt {
            kind,
            span: stmt.span,
        })
    }

    /// A stored field that an assignment replaces. `receiver` is the source
    /// of the checked `owner`.
    fn check_field_target(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
        owner: HirExpr,
        def: DefId,
        args: &[Ty],
        span: Span,
    ) -> (HirAssignTarget, Ty) {
        let ty = self.where_env.normalize(self.ctx, &owner.ty);
        let is_class = matches!(ty, Ty::Class { .. });
        let name = self.ctx.def_name(def);
        let wildcard = (HirAssignTarget::Wildcard, Ty::Error);
        let is_named = |property: &ComputedPropInfo| property.name == field.name;
        if self.ctx.computed_properties(def).iter().any(is_named) {
            self.bag.emit(
                Diagnostic::error(format!(
                    "cannot assign to read-only computed property `{name}.{}`",
                    field.name
                ))
                .with_code("E0338")
                .with_primary_label(field.span, "computed properties have no setter"),
            );
            return wildcard;
        }
        let mut stored = self.ctx.stored_fields(def).iter();
        let Some(info) = stored.find(|f| f.name == field.name).cloned() else {
            let kind = if is_class { "class" } else { "type" };
            self.bag.emit(
                Diagnostic::error(format!(
                    "{kind} `{}` has no field `{}`",
                    self.ctx.display_ty(&ty),
                    field.name
                ))
                .with_code("E0341")
                .with_primary_label(field.span, "unknown field"),
            );
            return wildcard;
        };
        if self.ctx.is_actor(&ty) {
            self.check_actor_field(&owner, &info.name, field.span);
        }
        if self.ctx.def_module(def) != Some(self.module_id) && !info.vis.is_pub() {
            let kind = if is_class { "class " } else { "" };
            self.bag.emit(
                Diagnostic::error(format!(
                    "field `{}` of {kind}`{name}` is private",
                    info.name
                ))
                .with_code("E0339")
                .with_primary_label(field.span, "private field"),
            );
        }
        // `init` stores each field for the first time. A class `var` field
        // can change through a `let` binding. A struct is replaced instead.
        let is_self = matches!(receiver.kind, ExprKind::SelfVal);
        let refusal = if is_self && self.func_kind == FuncKind::Init {
            None
        } else if is_self && !is_class {
            Some((
                format!(
                    "cannot mutate `self.{}`: struct `self` is immutable",
                    field.name
                ),
                span,
                "return a replacement using `self.copy(...)` instead",
            ))
        } else if !info.is_var {
            let on = if is_class {
                format!(" on class `{name}`")
            } else {
                String::new()
            };
            Some((
                format!(
                    "cannot assign to immutable `let` field `{}`{on}",
                    field.name
                ),
                field.span,
                "field declared with `let`",
            ))
        } else if !is_class && !self.check_mutable_value_path(&owner) {
            Some((
                format!(
                    "cannot mutate field `{}` through an immutable value path",
                    field.name
                ),
                span,
                "binding or enclosing path is immutable (`let`)",
            ))
        } else {
            None
        };
        if let Some((message, span, label)) = refusal {
            self.bag.emit(
                Diagnostic::error(message)
                    .with_code("E0340")
                    .with_primary_label(span, label),
            );
        }
        let subst = bind_generics(self.ctx.nominal_generics(def), args);
        let target = HirAssignTarget::Field {
            receiver: Box::new(owner),
            field_index: info.index,
            field_name: info.name,
            is_class_field: is_class,
            is_weak: is_class && info.is_weak,
        };
        (target, info.ty.substitute(&subst, None))
    }

    /// The pattern and value of a `let` or `var`.
    fn check_binding(
        &mut self,
        keyword: &str,
        pattern: &ast::Pattern,
        ty: &Option<ast::TypeExpr>,
        init: &Option<Expr>,
        span: Span,
    ) -> (HirPattern, Option<HirExpr>) {
        let declared = ty.as_ref().map(|ty| self.resolve_type(ty));
        let init = init
            .as_ref()
            .map(|init| self.check_expr(init, declared.as_ref()))
            .map(|init| self.convert_function(init, declared.as_ref()));
        if let (Some(ty), Some(init)) = (&declared, &init) {
            self.check_fits(ty, init, init.span, "initializer");
        }
        let ty = declared.or_else(|| Some(init.as_ref()?.ty.clone()));
        let ty = ty.unwrap_or_else(|| {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{keyword}` declaration requires either a type annotation or an initializer"
                ))
                .with_code("E0330")
                .with_primary_label(span, "type cannot be inferred"),
            );
            Ty::Error
        });
        (self.check_pattern(pattern, &ty, keyword == "var"), init)
    }

    fn check_conditions(&mut self, conditions: &[IfCondition]) -> Vec<HirCondition> {
        let mut out = Vec::with_capacity(conditions.len());
        for cond in conditions {
            match cond {
                IfCondition::Expr(e) => {
                    let he = self.check_expr(e, Some(&Ty::Bool));
                    self.check_assignable(&Ty::Bool, &he.ty, e.span, "condition");
                    out.push(HirCondition::Expr(he));
                }
                IfCondition::Let {
                    pattern,
                    ty,
                    value,
                    span,
                } => {
                    let hv = match (value, &pattern.kind) {
                        (Some(v), _) => self.check_expr(v, None),
                        (None, ast::PatternKind::Binding { name, .. }) => {
                            let ident_expr = Expr {
                                id: ast::NodeId::DUMMY,
                                kind: ExprKind::Ident(name.clone()),
                                span: name.span,
                            };
                            self.check_expr(&ident_expr, None)
                        }
                        // The parser has reported the missing value.
                        (None, _) => HirExpr::error(*span),
                    };
                    let unwrapped = self.unwrap_condition(&hv.ty, *span);
                    let final_ty = if let Some(te) = ty {
                        let a = self.resolve_type(te);
                        self.check_assignable(&a, &unwrapped, *span, "`if let` binding");
                        a
                    } else {
                        unwrapped
                    };
                    out.push(self.bind_condition(pattern, &final_ty, hv));
                }
                IfCondition::Case { pattern, value, .. } => {
                    let hv = self.check_expr(value, None);
                    let hp = self.check_pattern(pattern, &hv.ty, false);
                    out.push(HirCondition::Case {
                        pattern: hp,
                        value: hv,
                    });
                }
            }
        }
        out
    }

    fn resolve_for_iterable(
        &mut self,
        iter_ty: &Ty,
        span: Span,
    ) -> (Option<crate::ids::ConformanceId>, Ty, Ty) {
        let norm = self.where_env.normalize(self.ctx, iter_ty);
        if norm.is_error() {
            return (None, Ty::Error, Ty::Error);
        }
        let iterable_def = WellKnown::Iterable.def_id();
        let sequence_def = WellKnown::Sequence.def_id();
        let cursor_def = WellKnown::Cursor.def_id();
        if let Some(item) = builtin_iterable_item(&norm) {
            return (None, crate::traits::iter_projection(norm), item);
        }
        if satisfies_trait(self.ctx, &norm, iterable_def, &self.where_env) {
            // A cursor borrows the current position. A Sequence opens one
            // fresh cursor, and a scoped Iterable supplies its own factory.
            let id = [iterable_def, sequence_def]
                .into_iter()
                .find_map(|trait_def| {
                    find_conformance(self.ctx, &norm, trait_def, &self.where_env).map(|(c, _)| c.id)
                });
            let cursor = if satisfies_trait(self.ctx, &norm, cursor_def, &self.where_env) {
                norm
            } else {
                self.where_env
                    .normalize(self.ctx, &crate::traits::iter_projection(norm))
            };
            let item = self.where_env.normalize(
                self.ctx,
                &Ty::AssocProj {
                    base: Box::new(cursor.clone()),
                    trait_def: cursor_def,
                    assoc_name: "Item".to_string(),
                },
            );
            return (id, cursor, item);
        }

        if crate::ranges::report_walk(self.ctx, &norm, iterable_def, span, self.bag) {
            return (None, Ty::Error, Ty::Error);
        }
        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` does not conform to `Iterable` and cannot be used in a `for` loop",
                self.ctx.display_ty(&norm)
            ))
            .with_code("E0334")
            .with_primary_label(span, "expected an `Iterable` type"),
        );
        (None, Ty::Error, Ty::Error)
    }

    fn unwrap_optional_ty(&mut self, ty: &Ty, span: Span) -> Ty {
        self.unwrap_optional_or(ty, span, None)
    }

    /// `hint` explains what to write when the type is no optional.
    fn unwrap_optional_or(&mut self, ty: &Ty, span: Span, hint: Option<&str>) -> Ty {
        let norm = self.where_env.normalize(self.ctx, ty);
        match norm {
            Ty::Optional(inner) => *inner,
            Ty::Error => Ty::Error,
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "optional unwrapping requires an optional `T?`, found `{}`",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0335")
                    .with_primary_label(span, "expected an optional type")
                    .with_hint(hint),
                );
                Ty::Error
            }
        }
    }

    /// Checks assignment destination mutability (`let` deep value-path immutability,
    /// struct `self` immutability outside `init`, computed properties read-only,
    /// dictionary subscript `V` vs `V?` write rule).
    // Contextual typing can leave the expected array type on an expression
    // after reporting an incompatible element. Appending it would also fail.
    fn invalid_array_operands(&self, lhs: &Ty, before: usize) -> bool {
        matches!(lhs, Ty::Array(_))
            && self
                .bag
                .diagnostics()
                .iter()
                .skip(before)
                .any(Diagnostic::is_error)
    }

    fn compound_assignment_error(
        &self,
        op: BinaryOp,
        target: &HirAssignTarget,
        lhs: &Ty,
        rhs: &Ty,
        span: Span,
    ) -> Option<Diagnostic> {
        let error = if matches!(target, HirAssignTarget::Index { is_dict: true, .. }) {
            Diagnostic::error("a dictionary subscript reads an optional value").with_primary_label(
                span,
                "unwrap the current value or supply a default with `??` before assigning",
            )
        } else if let Some(help) = array_addition_help(op, lhs, rhs) {
            Diagnostic::error("arrays do not support compound assignment with `+=`")
                .with_primary_label(span, "appending returns a new array")
                .with_help(format!("{help} and assign the result back to the variable"))
        } else if !supports_arithmetic(op, lhs) {
            Diagnostic::error(format!(
                "compound assignment is not defined for `{}`",
                self.ctx.display_ty(lhs)
            ))
            .with_primary_label(span, "unsupported operation on this target")
        } else {
            return None;
        };
        Some(error.with_code("E0331"))
    }

    fn check_assign_target(&mut self, target: &AssignTarget) -> (HirAssignTarget, Ty) {
        match target {
            AssignTarget::Wildcard(_) => (HirAssignTarget::Wildcard, self.fresh_infer()),
            AssignTarget::Tuple { elems, .. } => {
                let mut h_elems = Vec::with_capacity(elems.len());
                let mut tys = Vec::with_capacity(elems.len());
                for e in elems {
                    let (ht, ty) = self.check_assign_target(e);
                    h_elems.push(ht);
                    tys.push(TupleFieldTy { label: None, ty });
                }
                (HirAssignTarget::Tuple(h_elems), Ty::Tuple(tys))
            }
            AssignTarget::Place(expr) => self.check_place_write(expr),
        }
    }

    fn check_place_write(&mut self, expr: &Expr) -> (HirAssignTarget, Ty) {
        match &expr.kind {
            ExprKind::Ident(ident) => {
                if let Some(loc) = self.lookup_local(&ident.name) {
                    self.record_capture(loc, true, false, ident.span);
                    let ty = self.locals[loc.index()].ty.clone();
                    return (HirAssignTarget::Local(loc), ty);
                }
                if let Some(&ml_id) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.values.get(&ident.name))
                {
                    let ty = self.ctx.module_lets[&ml_id].ty.clone();
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot assign to immutable module binding `{}`",
                            ident.name
                        ))
                        .with_code("E0336")
                        .with_primary_label(ident.span, "module bindings are immutable"),
                    );
                    return (HirAssignTarget::Wildcard, ty);
                }
                self.bag.emit(
                    Diagnostic::error(format!("cannot find `{}` in this scope", ident.name))
                        .with_code("E0337")
                        .with_primary_label(ident.span, "undefined variable"),
                );
                (HirAssignTarget::Wildcard, Ty::Error)
            }
            ExprKind::FieldAccess { receiver, field } => {
                if let Some((kind, _)) = self.integer_limit(receiver, field) {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot assign to read-only property `{kind}.{}`",
                            field.name
                        ))
                        .with_code("E0338")
                        .with_primary_label(field.span, "integer limits are constants"),
                    );
                    return (HirAssignTarget::Wildcard, Ty::Error);
                }
                let rec_hir = self.check_expr(receiver, None);
                let rec_ty = self.where_env.normalize(self.ctx, &rec_hir.ty);
                match &rec_ty {
                    Ty::Struct { def, args } | Ty::Class { def, args } => {
                        self.check_field_target(receiver, field, rec_hir, *def, args, expr.span)
                    }
                    Ty::Error => (HirAssignTarget::Wildcard, Ty::Error),
                    _ => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "cannot assign to field `{}` on type `{}`",
                                field.name,
                                self.ctx.display_ty(&rec_ty)
                            ))
                            .with_code("E0341")
                            .with_primary_label(field.span, "invalid field assignment"),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
                    }
                }
            }
            ExprKind::Index { receiver, index } => {
                let rec_hir = self.check_expr(receiver, None);
                let rec_ty = self.where_env.normalize(self.ctx, &rec_hir.ty);
                if !self.check_mutable_value_path(&rec_hir) {
                    self.bag.emit(
                        Diagnostic::error("cannot assign through subscript on an immutable value")
                            .with_code("E0340")
                            .with_primary_label(expr.span, "binding is immutable (`let`)"),
                    );
                }
                match rec_ty {
                    Ty::Dict(k, v) => {
                        let idx_hir = self.check_expr(index, Some(&k));
                        self.check_assignable(&k, &idx_hir.ty, index.span, "dictionary key");
                        // Dictionary write takes `V` directly (NOT `V?`!), so `counts["Ada"] = nil`
                        // is rejected when `V` is non-optional (`guide/src/strings-and-collections.md#distinguishing-nil-values-from-absent-keys-k-v`)!
                        (
                            HirAssignTarget::Index {
                                receiver: Box::new(rec_hir),
                                index: Box::new(idx_hir),
                                is_dict: true,
                            },
                            *v,
                        )
                    }
                    Ty::Array(elem) => {
                        let idx_hir = self.check_expr(index, Some(&Ty::int()));
                        self.check_assignable(&Ty::int(), &idx_hir.ty, index.span, "array index");
                        (
                            HirAssignTarget::Index {
                                receiver: Box::new(rec_hir),
                                index: Box::new(idx_hir),
                                is_dict: false,
                            },
                            *elem,
                        )
                    }
                    Ty::String => {
                        self.bag.emit(
                            Diagnostic::error(
                                "strings cannot be indexed or mutated by integer subscript",
                            )
                            .with_code("E0342")
                            .with_primary_label(
                                expr.span,
                                "integer indexing on `String` is not allowed",
                            ),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
                    }
                    Ty::Error => (HirAssignTarget::Wildcard, Ty::Error),
                    other => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "type `{}` does not support subscript assignment",
                                self.ctx.display_ty(&other)
                            ))
                            .with_code("E0342")
                            .with_primary_label(expr.span, "cannot subscript-assign"),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
                    }
                }
            }
            _ => {
                self.bag.emit(
                    Diagnostic::error("invalid assignment target")
                        .with_code("E0336")
                        .with_primary_label(expr.span, "cannot assign to this expression"),
                );
                (HirAssignTarget::Wildcard, Ty::Error)
            }
        }
    }

    /// Every enclosing value field must be writable. A class field ends
    /// the walk because mutation changes the object, not its owning binding.
    fn check_mutable_value_path(&mut self, expr: &HirExpr) -> bool {
        match &expr.kind {
            HirExprKind::Local(id) => {
                let local = &self.locals[id.index()];
                let writable = local.is_var || (local.is_self && self.func_kind == FuncKind::Init);
                if writable {
                    self.record_capture(*id, true, false, expr.span);
                }
                writable
            }
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                ..
            } => match self.where_env.normalize(self.ctx, &receiver.ty) {
                Ty::Class { def, .. } => self
                    .ctx
                    .classes
                    .get(&def)
                    .and_then(|class| class.fields.get(*field_index))
                    .is_some_and(|field| field.is_var),
                Ty::Struct { def, .. } => {
                    self.ctx
                        .structs
                        .get(&def)
                        .and_then(|record| record.fields.get(*field_index))
                        .is_some_and(|field| field.is_var)
                        && self.check_mutable_value_path(receiver)
                }
                _ => false,
            },
            HirExprKind::Index {
                receiver,
                is_dict: false,
                ..
            }
            | HirExprKind::TupleIndex { receiver, .. } => self.check_mutable_value_path(receiver),
            _ => false,
        }
    }

    fn check_subpattern(
        &mut self,
        pat: &Pattern,
        expected_ty: &Ty,
        bindings: &mut or_patterns::Bindings,
    ) -> HirPattern {
        let norm_ty = self.where_env.normalize(self.ctx, expected_ty);
        let kind = match &pat.kind {
            PatternKind::Wildcard => HirPatternKind::Wildcard,
            PatternKind::Binding { name, .. } => {
                HirPatternKind::Binding(self.pattern_binding(name, &norm_ty, bindings))
            }
            PatternKind::Literal(lit) => {
                let (hlit, lit_ty) = match lit {
                    PatLiteral::Int { value, negated, .. } => {
                        let (kind, Some(value)) =
                            self.check_integer_literal(*value, *negated, Some(&norm_ty), pat.span)
                        else {
                            return HirPattern {
                                kind: HirPatternKind::Error,
                                ty: norm_ty,
                                span: pat.span,
                            };
                        };
                        (HirPatLiteral::Int(value), Ty::Int(kind))
                    }
                    PatLiteral::Float { raw, negated } => {
                        let mut v: f64 = raw.replace('_', "").parse().unwrap_or(0.0);
                        if *negated {
                            v = -v;
                        }
                        (HirPatLiteral::FloatBits(v.to_bits()), Ty::Float64)
                    }
                    PatLiteral::Bool(b) => (HirPatLiteral::Bool(*b), Ty::Bool),
                    PatLiteral::String(s) => (HirPatLiteral::String(s.clone()), Ty::String),
                    PatLiteral::Nil => {
                        if !matches!(norm_ty, Ty::Optional(_) | Ty::Error) {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "`nil` pattern requires an optional type, found `{}`",
                                    self.ctx.display_ty(&norm_ty)
                                ))
                                .with_code("E0343")
                                .with_primary_label(pat.span, "not an optional type"),
                            );
                        }
                        (HirPatLiteral::Nil, norm_ty.clone())
                    }
                };
                if !norm_ty.is_error() && lit_ty != norm_ty {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "pattern literal of type `{}` does not match `{}`",
                            self.ctx.display_ty(&lit_ty),
                            self.ctx.display_ty(&norm_ty)
                        ))
                        .with_code("E0343")
                        .with_primary_label(pat.span, "mismatched pattern type"),
                    );
                }
                HirPatternKind::Literal(hlit)
            }
            PatternKind::Tuple(elems) => {
                let elem_tys: Vec<Ty> = match &norm_ty {
                    Ty::Tuple(fields) => {
                        if fields.len() != elems.len() {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "tuple pattern has {} elements, expected {}",
                                    elems.len(),
                                    fields.len()
                                ))
                                .with_code("E0344")
                                .with_primary_label(pat.span, "tuple arity mismatch"),
                            );
                        }
                        fields.iter().map(|f| f.ty.clone()).collect()
                    }
                    Ty::Error => vec![Ty::Error; elems.len()],
                    _ => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "tuple pattern cannot match type `{}`",
                                self.ctx.display_ty(&norm_ty)
                            ))
                            .with_code("E0344")
                            .with_primary_label(pat.span, "not a tuple type"),
                        );
                        vec![Ty::Error; elems.len()]
                    }
                };
                let subs = elems
                    .iter()
                    .enumerate()
                    .map(|(i, p)| {
                        self.check_subpattern(p, elem_tys.get(i).unwrap_or(&Ty::Error), bindings)
                    })
                    .collect();
                HirPatternKind::Tuple(subs)
            }
            PatternKind::EnumCase {
                path,
                case_name,
                args,
                ..
            } => {
                if let Some((enum_def, tag, payload_tys)) =
                    self.resolve_enum_case(&norm_ty, &case_name.name)
                {
                    if let Some(path) = path {
                        self.check_pattern_qualifier(path, &norm_ty);
                    }
                    let payload_tys =
                        self.pattern_payload_types(&case_name.name, pat.span, args, payload_tys);
                    let hargs = args
                        .iter()
                        .enumerate()
                        .map(|(i, a)| {
                            self.check_subpattern(
                                a,
                                payload_tys.get(i).unwrap_or(&Ty::Error),
                                bindings,
                            )
                        })
                        .collect();
                    HirPatternKind::EnumCase {
                        enum_def,
                        tag,
                        case_name: case_name.name.clone(),
                        args: hargs,
                    }
                } else {
                    if !norm_ty.is_error() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "type `{}` has no enum case `.{}`",
                                self.ctx.display_ty(&norm_ty),
                                case_name.name
                            ))
                            .with_code("E0346")
                            .with_primary_label(case_name.span, "unknown enum case"),
                        );
                    }
                    HirPatternKind::Error
                }
            }
            PatternKind::Or(alts) => self.check_alternatives(alts, &norm_ty, bindings),
            PatternKind::Error => HirPatternKind::Error,
        };

        HirPattern {
            kind,
            ty: norm_ty,
            span: pat.span,
        }
    }

    fn resolve_enum_case(&self, ty: &Ty, case_name: &str) -> Option<(DefId, u32, Vec<Ty>)> {
        let norm = self.where_env.normalize(self.ctx, ty);
        match norm {
            Ty::Optional(inner) => match case_name {
                "none" => Some((WellKnown::Optional.def_id(), 0, vec![])),
                "some" => Some((WellKnown::Optional.def_id(), 1, vec![*inner])),
                _ => None,
            },
            Ty::Result { ok, err } => match case_name {
                "ok" => Some((WellKnown::Result.def_id(), 0, vec![*ok])),
                "err" => Some((WellKnown::Result.def_id(), 1, vec![*err])),
                _ => None,
            },
            Ty::Enum { def, args } => {
                let einfo = self.ctx.enums.get(&def)?;
                let c = einfo.cases.iter().find(|c| c.name == case_name)?;
                Some((def, c.tag, results::specialized_payload(einfo, c, &args)))
            }
            _ => None,
        }
    }

    /// A context can hint at an operand's type without converting it. Erase
    /// only complete values destined for an existential, so e.g. the two
    /// operands of an addition are still concrete when the result is boxed.
    fn check_value(&mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        let value = self.check_expr(expr, expected);
        self.convert(value, expected)
    }

    fn convert(&mut self, value: HirExpr, expected: Option<&Ty>) -> HirExpr {
        let value = self.convert_function(value, expected);
        self.box_existential(value, expected)
    }

    /// A sendable function can stand for a plain one. The other direction
    /// needs a proof for the captures, which the closure checks supply later.
    fn convert_function(&mut self, value: HirExpr, expected: Option<&Ty>) -> HirExpr {
        let Some(wanted) = expected
            .map(|ty| self.where_env.normalize(self.ctx, ty))
            .and_then(|ty| ty.function_is_send())
        else {
            return value;
        };
        let ty = self.where_env.normalize(self.ctx, &value.ty);
        if ty.function_is_send().is_none_or(|held| held == wanted) {
            return value;
        }
        let span = value.span;
        HirExpr {
            ty: ty.with_function_send(wanted),
            kind: HirExprKind::ConvertFunction(Box::new(value)),
            span,
        }
    }

    fn box_existential(&mut self, value: HirExpr, expected: Option<&Ty>) -> HirExpr {
        let Some(expected @ Ty::Existential { traits, .. }) = expected else {
            return value;
        };
        if value.ty == *expected || matches!(value.ty, Ty::Error | Ty::Never) {
            return value;
        }
        // Validate conformance and the Send bound before erasing the type.
        let span = value.span;
        self.check_assignable(expected, &value.ty, span, "existential conversion");
        let conformance = traits.first().and_then(|&bound| {
            find_conformance(self.ctx, &value.ty, bound, &self.where_env).map(|(c, _)| c.id)
        });
        HirExpr {
            kind: HirExprKind::BoxExistential {
                inner: Box::new(value),
                conformance,
            },
            ty: expected.clone(),
            span,
        }
    }

    /// Array elements, dictionary keys, and dictionary values each share
    /// one type. In [nil, .some(2)] the second item completes the first.
    fn check_literal_item<'b>(
        &mut self,
        expr: &Expr,
        ty: &mut Option<Ty>,
        previous: impl Iterator<Item = &'b mut HirExpr>,
        context: &str,
    ) -> HirExpr {
        let hint = ty.as_ref().filter(|t| self.has_hint(t));
        let item = self.check_expr(expr, hint);
        let item = self.convert_function(item, ty.as_ref());
        if let Some(expected) = ty {
            self.check_fits(expected, &item, expr.span, context);
            if results::refine(expected, &item.ty) {
                for earlier in previous {
                    results::complete_argument(self.ctx, earlier, expected);
                }
            }
        } else if !item.ty.is_error() {
            *ty = Some(item.ty.clone());
        }
        item
    }

    fn check_expr(&mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        let result = self.infer_expression(expr, expected);
        if !result.ty.fits_expansion(None, None) {
            self.bag.emit(crate::ty::expansion_error(expr.span));
            return HirExpr::error(expr.span);
        }
        result
    }

    fn check_integer_literal(
        &mut self,
        magnitude: u128,
        negative: bool,
        expected: Option<&Ty>,
        span: Span,
    ) -> (IntKind, Option<i128>) {
        let kind = match expected {
            Some(Ty::Int(kind)) => *kind,
            _ => IntKind::Int,
        };
        match integer_literal(kind, magnitude, negative) {
            Ok(value) => (kind, Some(value)),
            Err(message) => {
                self.bag.emit(
                    Diagnostic::error(message)
                        .with_code("E0347")
                        .with_primary_label(span, format!("does not fit in `{kind}`")),
                );
                (kind, None)
            }
        }
    }

    fn integer_expression(
        &mut self,
        magnitude: u128,
        negative: bool,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        // Keep the known type for users of a failed binding. There is no
        // representable value to put in the HIR or pass on to codegen.
        let (kind, value) = self.check_integer_literal(magnitude, negative, expected, span);
        HirExpr {
            kind: match value {
                Some(value) => HirExprKind::IntLit { value, kind },
                None => HirExprKind::Error,
            },
            ty: Ty::Int(kind),
            span,
        }
    }

    fn infer_expression(&mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        let discards = std::mem::take(&mut self.discards);
        let span = expr.span;
        let literal = self.literal_hint(expr, expected);
        let expected = literal.as_ref().or(expected);
        match &expr.kind {
            ExprKind::Grouped(inner) => self.check_expr(inner, expected),
            ExprKind::IntLit { value, .. } => {
                self.integer_expression(*value, false, expected, span)
            }
            ExprKind::FloatLit { raw } => {
                let val = raw.replace('_', "").parse::<f64>().unwrap_or(0.0);
                HirExpr {
                    kind: HirExprKind::FloatLit(val),
                    ty: Ty::Float64,
                    span,
                }
            }
            ExprKind::BoolLit(b) => HirExpr {
                kind: HirExprKind::BoolLit(*b),
                ty: Ty::Bool,
                span,
            },
            ExprKind::NilLit => {
                // A fresh closure result alone gives no context for a
                // literal. The diagnostic should ask for an annotation.
                let ty = match expected.filter(|ty| self.has_hint(ty)) {
                    Some(t @ Ty::Optional(_)) => t.clone(),
                    Some(Ty::Error) => Ty::Error,
                    Some(other) => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "`nil` requires an optional type, expected `{}`",
                                self.ctx.display_ty(other)
                            ))
                            .with_code("E0348")
                            .with_primary_label(span, "expected non-optional value"),
                        );
                        Ty::Error
                    }
                    None => {
                        self.bag.emit(
                            Diagnostic::error(
                                "cannot infer optional type for `nil` without context",
                            )
                            .with_code("E0348")
                            .with_primary_label(span, "add a type annotation such as `Int?`"),
                        );
                        Ty::Error
                    }
                };
                HirExpr {
                    kind: HirExprKind::NilLit,
                    ty,
                    span,
                }
            }
            ExprKind::StringLit(s) => HirExpr {
                kind: HirExprKind::StringLit(s.clone()),
                ty: Ty::String,
                span,
            },
            ExprKind::InterpolatedString(parts) => {
                let mut hparts = Vec::with_capacity(parts.len());
                for p in parts {
                    match p {
                        StringPart::Literal(lit) => {
                            hparts.push(HirStringPart::Literal(lit.clone()))
                        }
                        StringPart::Formatted(field) => {
                            let value = Box::new(self.check_expr(&field.value, None));
                            let width = field
                                .width
                                .as_ref()
                                .map(|e| Box::new(self.check_expr(e, Some(&Ty::int()))));
                            let precision = field
                                .precision
                                .as_ref()
                                .map(|e| Box::new(self.check_expr(e, Some(&Ty::int()))));
                            let checked = crate::hir::HirFormatField {
                                span: field.span,
                                value,
                                width,
                                precision,
                                label: field.label.clone(),
                                conversion: field.conversion,
                                spec: field.spec.clone(),
                            };
                            crate::formatting::check_field(
                                self.ctx,
                                &self.where_env,
                                &checked,
                                self.bag,
                            );
                            hparts.push(HirStringPart::Formatted(Box::new(checked)));
                        }
                    }
                }
                HirExpr {
                    kind: HirExprKind::InterpolatedString(hparts),
                    ty: Ty::String,
                    span,
                }
            }
            ExprKind::SelfVal => {
                if let Some(loc) = self.lookup_local("self") {
                    self.record_capture(loc, false, false, span);
                    let ty = self.locals[loc.index()].ty.clone();
                    HirExpr {
                        kind: HirExprKind::Local(loc),
                        ty,
                        span,
                    }
                } else {
                    self.bag.emit(
                        Diagnostic::error("`self` is not available in this context")
                            .with_code("E0349")
                            .with_primary_label(span, "no `self` receiver in scope"),
                    );
                    HirExpr::error(span)
                }
            }
            ExprKind::Ident(ident) => {
                if let Some(loc) = self.lookup_local(&ident.name) {
                    self.record_capture(loc, false, false, ident.span);
                    let ty = self.locals[loc.index()].ty.clone();
                    return HirExpr {
                        kind: HirExprKind::Local(loc),
                        ty,
                        span,
                    };
                }
                if let Some(&ml_id) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.values.get(&ident.name))
                {
                    let ty = self.ctx.module_lets[&ml_id].ty.clone();
                    return HirExpr {
                        kind: HirExprKind::ModuleLet(ml_id),
                        ty,
                        span,
                    };
                }
                // Check if this is a bare function value reference (`makeCache`, `tracedScope`, etc.)!
                if let Some(defs) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.funcs_by_base.get(&ident.name))
                    && defs.len() == 1
                {
                    let fdef = defs[0];
                    return self.function_reference(fdef, None, expected, span);
                }
                // Fall back to a unique public function from an imported standard library module.
                let std_fn_refs: Vec<DefId> = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .map(|m| m.imports.clone())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|&imp_mid| imp_mid != self.module_id && imp_mid != ModuleId::PRELUDE)
                    .flat_map(|imp_mid| {
                        self.ctx
                            .modules
                            .get(&imp_mid)
                            .filter(|s| s.package_id == PackageId::STD)
                            .and_then(|s| s.funcs_by_base.get(&ident.name))
                            .into_iter()
                            .flatten()
                            .copied()
                            .filter(|d| self.ctx.funcs.get(d).is_some_and(|f| f.vis.is_pub()))
                            .collect::<Vec<_>>()
                    })
                    .collect();
                if std_fn_refs.len() == 1 {
                    let fdef = std_fn_refs[0];
                    return self.function_reference(fdef, None, expected, span);
                }
                let error = self
                    .ctx
                    .test_import_error(self.module_id, &ident.name, ident.span)
                    .or_else(|| {
                        self.ctx
                            .test_std_item_error(self.module_id, &ident.name, ident.span, false)
                    })
                    .or_else(|| self.unusable_name(ident, expected))
                    .unwrap_or_else(|| {
                        Diagnostic::error(format!(
                            "cannot find value `{}` in this scope",
                            ident.name
                        ))
                        .with_code("E0337")
                        .with_primary_label(ident.span, "not found in scope")
                        .with_hint(hints::value(&ident.name))
                    });
                self.bag.emit(error);
                HirExpr::error(span)
            }
            ExprKind::ImplicitMember(member) => {
                // Contextual unit enum case (e.g. `.none`, `.absent`, `.nfc`, `.granted`)!
                let Some(exp) = expected.filter(|ty| self.has_hint(ty)) else {
                    if self.ret_ty.is_error() && expected.is_some() {
                        return HirExpr::error(span);
                    }
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot infer enum type for `.{}` without contextual type",
                            member.name
                        ))
                        .with_code("E0350")
                        .with_primary_label(span, "add a type annotation or qualify the enum type"),
                    );
                    return HirExpr::error(span);
                };
                if exp.is_error() {
                    return HirExpr::error(span);
                }
                if let Some((enum_def, tag, _)) = self.resolve_enum_case(exp, &member.name) {
                    if let Some(case) = self.enum_case(enum_def, tag) {
                        self.check_enum_unit(&case, span);
                    }
                    return HirExpr {
                        kind: HirExprKind::EnumUnit { enum_def, tag },
                        ty: exp.clone(),
                        span,
                    };
                }
                let mut error = Diagnostic::error(format!(
                    "type `{}` has no member `.{}`",
                    self.ctx.display_ty(exp),
                    member.name
                ))
                .with_code("E0352")
                .with_primary_label(span, "unknown enum case");
                if let Some(fix) = self.wrap_case(exp, member, span) {
                    error = error.with_suggestion(fix);
                }
                // A leading dot selects only cases, so name the type instead.
                let constant = exp
                    .nominal_def()
                    .and_then(|def| self.constant_help(def, &member.name));
                if let Some(help) = constant {
                    error = error.with_help(help);
                }
                self.bag.emit(error);
                HirExpr::error(span)
            }
            ExprKind::Tuple(elems) => {
                if elems.is_empty() {
                    return HirExpr {
                        kind: HirExprKind::Tuple(vec![]),
                        ty: Ty::Void,
                        span,
                    };
                }
                let exp_fields: Option<&[TupleFieldTy]> = match expected {
                    Some(Ty::Tuple(fs)) if fs.len() == elems.len() => Some(fs.as_slice()),
                    _ => None,
                };
                let mut h_elems = Vec::with_capacity(elems.len());
                let mut field_tys = Vec::with_capacity(elems.len());
                for (i, e) in elems.iter().enumerate() {
                    let exp_i = exp_fields.map(|fs| &fs[i].ty);
                    let he = self.check_value(&e.value, exp_i);
                    field_tys.push(TupleFieldTy {
                        label: e.label.as_ref().map(|l| l.name.clone()),
                        ty: he.ty.clone(),
                    });
                    h_elems.push(he);
                }
                HirExpr {
                    kind: HirExprKind::Tuple(h_elems),
                    ty: Ty::Tuple(field_tys),
                    span,
                }
            }
            ExprKind::ArrayLit(elems) => {
                let exp_elem = match expected {
                    Some(Ty::Array(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                if elems.is_empty() {
                    let elem_ty = match exp_elem {
                        Some(t) => t.clone(),
                        None => {
                            self.bag.emit(
                                Diagnostic::error(
                                    "cannot infer element type of empty array literal `[]`",
                                )
                                .with_code("E0353")
                                .with_primary_label(span, "add a type annotation such as `[Int]`"),
                            );
                            Ty::Error
                        }
                    };
                    return HirExpr {
                        kind: HirExprKind::ArrayLit(vec![]),
                        ty: Ty::array(elem_ty),
                        span,
                    };
                }
                let mut h_elems = Vec::with_capacity(elems.len());
                let mut elem_ty = exp_elem.cloned();
                for e in elems {
                    let he = self.check_literal_item(
                        e,
                        &mut elem_ty,
                        h_elems.iter_mut(),
                        "array element",
                    );
                    h_elems.push(he);
                }
                HirExpr {
                    kind: HirExprKind::ArrayLit(h_elems),
                    ty: Ty::array(elem_ty.unwrap_or(Ty::Error)),
                    span,
                }
            }
            ExprKind::DictLit(pairs) => {
                let (exp_k, exp_v) = match expected {
                    Some(Ty::Dict(k, v)) => (Some(k.as_ref()), Some(v.as_ref())),
                    _ => (None, None),
                };
                if pairs.is_empty() {
                    if let (Some(k), Some(v)) = (exp_k, exp_v) {
                        return HirExpr {
                            kind: HirExprKind::DictLit(vec![]),
                            ty: Ty::dict(k.clone(), v.clone()),
                            span,
                        };
                    }
                    self.bag.emit(
                        Diagnostic::error(
                            "cannot infer key and value types of empty dictionary literal `[:]`",
                        )
                        .with_code("E0353")
                        .with_primary_label(span, "add a type annotation such as `[String: Int]`"),
                    );
                    return HirExpr {
                        kind: HirExprKind::DictLit(vec![]),
                        ty: Ty::dict(Ty::Error, Ty::Error),
                        span,
                    };
                }
                let mut h_pairs = Vec::with_capacity(pairs.len());
                let mut k_ty = exp_k.cloned();
                let mut v_ty = exp_v.cloned();
                for (k, v) in pairs {
                    let hk = self.check_literal_item(
                        k,
                        &mut k_ty,
                        h_pairs.iter_mut().map(|(k, _)| k),
                        "dictionary key",
                    );
                    let hv = self.check_literal_item(
                        v,
                        &mut v_ty,
                        h_pairs.iter_mut().map(|(_, v)| v),
                        "dictionary value",
                    );
                    h_pairs.push((hk, hv));
                }
                HirExpr {
                    kind: HirExprKind::DictLit(h_pairs),
                    ty: Ty::dict(k_ty.unwrap_or(Ty::Error), v_ty.unwrap_or(Ty::Error)),
                    span,
                }
            }
            ExprKind::Unary { op, operand } => {
                // Check a negative literal as a single signed value. Its
                // magnitude can be one larger than the positive maximum.
                if *op == UnaryOp::Neg
                    && let ExprKind::IntLit { value, .. } = operand.kind
                {
                    return self.integer_expression(value, true, expected, span);
                }
                let exp_op = match op {
                    UnaryOp::Not => Some(&Ty::Bool),
                    _ => expected,
                };
                let hop = self.check_expr(operand, exp_op);
                let ty = match op {
                    UnaryOp::Not => {
                        self.check_assignable(&Ty::Bool, &hop.ty, operand.span, "operand of `!`");
                        Ty::Bool
                    }
                    UnaryOp::Neg => {
                        if !hop.ty.is_error() && !hop.ty.is_int() && hop.ty != Ty::Float64 {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "cannot negate value of type `{}`",
                                    self.ctx.display_ty(&hop.ty)
                                ))
                                .with_code("E0354")
                                .with_primary_label(span, "expected numeric type"),
                            );
                        }
                        hop.ty.clone()
                    }
                    UnaryOp::BitNot => {
                        if !hop.ty.is_error() && !hop.ty.is_int() {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "bitwise not `~` requires an integer, found `{}`",
                                    self.ctx.display_ty(&hop.ty)
                                ))
                                .with_code("E0354")
                                .with_primary_label(span, "expected integer type"),
                            );
                        }
                        hop.ty.clone()
                    }
                };
                HirExpr {
                    kind: HirExprKind::Unary {
                        op: *op,
                        operand: Box::new(hop),
                    },
                    ty,
                    span,
                }
            }
            ExprKind::Binary { op, lhs, rhs } => self.check_binary(*op, lhs, rhs, expected, span),
            ExprKind::FieldAccess { receiver, field } => {
                self.check_field_access(receiver, field, expected, span)
            }
            ExprKind::TupleIndex {
                receiver,
                index,
                index_span,
            } => {
                let rec = self.check_expr(receiver, None);
                self.tuple_member(rec, *index, *index_span, span)
            }
            ExprKind::OptionalChain { receiver, member } => {
                self.check_optional_chain(receiver, member, expected, span)
            }
            ExprKind::Call {
                callee,
                type_args,
                args,
            } => self.check_call(callee, type_args, args, expected, span),
            ExprKind::MethodSelector {
                receiver,
                name,
                labels,
            } => self.check_method_selector(receiver.as_deref(), name, labels, expected, span),
            ExprKind::Index { receiver, index } => self.check_index(receiver, index, span),
            ExprKind::Propagate(inner) => {
                // Propagate `?` supplies the enclosing function's error type `E` as expected context!
                // (`guide/src/actors-locks-and-cleanup.md#actors-with-servicestate`)!
                let enclosing_err = self.propagation_error();
                let exp_inner = match (expected, enclosing_err) {
                    (Some(ok), Some(e)) => Some(Ty::result(ok.clone(), e)),
                    (None, Some(e)) => Some(Ty::result(self.fresh_infer(), e)),
                    _ => None,
                };
                let hinner = self.check_expr(inner, exp_inner.as_ref());
                let ok_ty = self.check_propagate_result(&hinner.ty, span);
                HirExpr {
                    kind: HirExprKind::Propagate(Box::new(hinner)),
                    ty: ok_ty,
                    span,
                }
            }
            ExprKind::ForceUnwrap(inner) => {
                let hinner = self.check_expr(inner, None);
                let ty = self.unwrap_optional_ty(&hinner.ty, span);
                HirExpr {
                    kind: HirExprKind::ForceUnwrap(Box::new(hinner)),
                    ty,
                    span,
                }
            }
            ExprKind::Closure {
                params,
                ret_ty,
                body,
            } => self.check_closure(params, ret_ty.as_deref(), body, expected, span),
            ExprKind::Block(blk) => {
                self.discards = discards;
                let hb = self.check_block(blk, expected);
                let ty = hb.ty.clone();
                HirExpr {
                    kind: HirExprKind::Block(hb),
                    ty,
                    span,
                }
            }
            ExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                self.scopes.push(HashMap::new());
                let hconds = self.check_conditions(conditions);
                self.discards = discards || else_branch.is_none();
                let mut hthen = self.check_block(then_branch, expected);
                self.scopes.pop();
                let mut helse = else_branch.as_ref().map(|eb| {
                    let hint = expected
                        .or_else(|| (!hthen.ty.is_never()).then_some(&hthen.ty))
                        .filter(|_| !discards || needs_context(eb));
                    self.discards = discards;
                    Box::new(self.check_value(eb, hint))
                });
                let ty = match &mut helse {
                    Some(eb) => {
                        if !hthen.ty.is_error()
                            && !eb.ty.is_error()
                            && !hthen.ty.is_never()
                            && !eb.ty.is_never()
                        {
                            results::complete_block(self.ctx, &mut hthen, &eb.ty);
                            results::complete_expr(self.ctx, eb, &hthen.ty);
                            if discards && !self.is_assignable(&hthen.ty, &eb.ty) {
                                ignore_block(&mut hthen);
                                ignore_value(eb);
                            }
                            self.check_fits(&hthen.ty, eb, eb.span, "`else` branch");
                        }
                        if hthen.ty.is_never() {
                            eb.ty.clone()
                        } else {
                            hthen.ty.clone()
                        }
                    }
                    None => Ty::Void,
                };
                HirExpr {
                    kind: HirExprKind::If {
                        conditions: hconds,
                        then_branch: hthen,
                        else_branch: helse,
                    },
                    ty,
                    span,
                }
            }
            ExprKind::Match { subject, arms } => {
                let hsubj = self.check_expr(subject, None);
                let mut harms: Vec<HirMatchArm> = Vec::with_capacity(arms.len());
                let mut arm_ty = expected.cloned();
                let mut differ = false;
                for arm in arms {
                    self.scopes.push(HashMap::new());
                    let hpat = self.check_pattern(&arm.pattern, &hsubj.ty, false);
                    let hguard = arm.guard.as_ref().map(|g| {
                        let hg = self.check_expr(g, Some(&Ty::Bool));
                        self.check_assignable(&Ty::Bool, &hg.ty, g.span, "match guard");
                        hg
                    });
                    let hint = arm_ty
                        .as_ref()
                        .filter(|_| !discards || needs_context(&arm.body));
                    self.discards = discards;
                    let hbody = if let ExprKind::Closure {
                        params,
                        ret_ty: None,
                        body,
                    } = &arm.body.kind
                        && params.is_empty()
                        && !matches!(hint, Some(Ty::Fn { .. }))
                    {
                        let hb = self.check_block(body, hint);
                        let ty = hb.ty.clone();
                        HirExpr {
                            kind: HirExprKind::Block(hb),
                            ty,
                            span: arm.body.span,
                        }
                    } else {
                        self.check_value(&arm.body, hint)
                    };
                    self.scopes.pop();
                    if discards
                        && let Some(at) = &arm_ty
                        && !self.is_assignable(at, &hbody.ty)
                    {
                        differ = true;
                    } else if let Some(at) = &mut arm_ty {
                        self.check_fits(at, &hbody, arm.body.span, "match arm");
                        if results::refine(at, &hbody.ty) {
                            for previous in &mut harms {
                                results::complete_expr(self.ctx, &mut previous.body, at);
                            }
                        }
                    } else if !hbody.ty.is_error() && !hbody.ty.is_never() {
                        arm_ty = Some(hbody.ty.clone());
                    }
                    harms.push(HirMatchArm {
                        pattern: hpat,
                        guard: hguard,
                        body: hbody,
                        span: arm.span,
                    });
                }

                if differ {
                    harms.iter_mut().for_each(|arm| ignore_value(&mut arm.body));
                    arm_ty = None;
                }

                // Use the same concrete subject as check_subpattern. A where
                // clause can identify an associated type with a payload enum.
                let subject_ty = self.where_env.normalize(self.ctx, &hsubj.ty);
                check_match_exhaustiveness(self.ctx, &subject_ty, &harms, span, self.bag);

                let final_ty = if hsubj.ty.is_never()
                    || (!harms.is_empty() && harms.iter().all(|arm| arm.body.ty.is_never()))
                {
                    Ty::Never
                } else {
                    arm_ty.unwrap_or(Ty::Void)
                };
                HirExpr {
                    kind: HirExprKind::Match {
                        subject: Box::new(hsubj),
                        arms: harms,
                    },
                    ty: final_ty,
                    span,
                }
            }
            ExprKind::Expect {
                expr,
                source_text,
                is_test_call: true,
            } => {
                let he = self.check_expr(expr, None);
                let shown = matches!(&he.ty, Ty::Result { err, .. }
                if [WellKnown::Debug, WellKnown::Display].iter().any(|text| {
                    satisfies_trait(self.ctx, err, text.def_id(), &self.where_env)
                }));
                HirExpr {
                    kind: HirExprKind::Expect {
                        expr: Box::new(he),
                        source_text: source_text.clone(),
                        debug_lhs: shown.then(|| "error".into()),
                    },
                    ty: Ty::Void,
                    span,
                }
            }
            ExprKind::Expect {
                expr, source_text, ..
            } => {
                let he = self.check_expr(expr, Some(&Ty::Bool));
                self.check_assignable(&Ty::Bool, &he.ty, expr.span, "`#expect` condition");
                let debug_lhs = match &he.kind {
                    HirExprKind::Binary {
                        op:
                            BinaryOp::Eq
                            | BinaryOp::Ne
                            | BinaryOp::Lt
                            | BinaryOp::Le
                            | BinaryOp::Gt
                            | BinaryOp::Ge,
                        lhs,
                        rhs,
                    } if [lhs, rhs].iter().all(|side| {
                        satisfies_trait(
                            self.ctx,
                            &side.ty,
                            WellKnown::Debug.def_id(),
                            &self.where_env,
                        )
                    }) =>
                    {
                        let base = expr.span.start.to_usize();
                        let start = lhs.span.start.to_usize().saturating_sub(base);
                        let end = lhs.span.end.to_usize().saturating_sub(base);
                        source_text.get(start..end).map(str::to_owned)
                    }
                    _ => None,
                };
                HirExpr {
                    kind: HirExprKind::Expect {
                        expr: Box::new(he),
                        source_text: source_text.clone(),
                        debug_lhs,
                    },
                    ty: Ty::Void,
                    span,
                }
            }
            ExprKind::Wildcard => {
                self.bag.emit(
                    Diagnostic::error("`_` discards a value and cannot be read")
                        .with_code("E0107")
                        .with_primary_label(span, "supply a value here"),
                );
                HirExpr::error(span)
            }
            ExprKind::SelfType | ExprKind::TypeApply { .. } => {
                self.bag.emit(
                    Diagnostic::error("expected a value, found a type")
                        .with_code("E0359")
                        .with_primary_label(span, "call a constructor or select a member"),
                );
                HirExpr::error(span)
            }
            ExprKind::Error => HirExpr::error(span),
        }
    }

    fn check_comparison(&mut self, op: BinaryOp, lhs: &Expr, rhs: &Expr, span: Span) -> HirExpr {
        let equality = matches!(op, BinaryOp::Eq | BinaryOp::Ne);
        let (left, right) = if equality && matches!(lhs.kind, ExprKind::NilLit) {
            let right = self.check_expr(rhs, None);
            (self.check_expr(lhs, Some(&right.ty)), right)
        } else {
            let left = self.check_expr(lhs, None);
            let right = if equality && self.refuse_optional_case(op, (lhs, &left.ty), rhs) {
                HirExpr::error(rhs.span)
            } else {
                self.check_expr(rhs, Some(&left.ty))
            };
            (left, right)
        };
        if !left.ty.is_error() && !right.ty.is_error() {
            let refused =
                equality && self.refuse_optional_operand(op, (lhs, &left.ty), (rhs, &right.ty));
            if !refused {
                self.check_assignable(&left.ty, &right.ty, rhs.span, "comparison operand");
            }
            // Testing for absence never calls equality on the wrapped value.
            // The same HIR as .isNone/.isSome also preserves short lifetimes.
            if equality && matches!(left.ty, Ty::Optional(_)) {
                let is_some = op == BinaryOp::Ne;
                if is_absent_literal(&right) {
                    return presence_test(left, is_some, span);
                }
                if is_absent_literal(&left) {
                    return presence_test(right, is_some, span);
                }
            }
            let required = if equality {
                WellKnown::Equatable
            } else {
                WellKnown::Comparable
            };
            if !satisfies_trait(self.ctx, &left.ty, required.def_id(), &self.where_env) {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "comparison requires `{}` to conform to `{}`",
                        self.ctx.display_ty(&left.ty),
                        self.ctx.def_name(required.def_id())
                    ))
                    .with_code("E0356")
                    .with_primary_label(
                        span,
                        if matches!(left.ty, Ty::Existential { .. }) {
                            "erased values can have different concrete types. Compare before erasure or use one named type parameter"
                        } else if equality {
                            "provide an Equatable implementation or compare individual values"
                        } else {
                            "implement Comparable or compare a property that has an order"
                        },
                    ),
                );
            }
        }
        HirExpr {
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(left),
                rhs: Box::new(right),
            },
            ty: Ty::Bool,
            span,
        }
    }

    fn check_binary(
        &mut self,
        op: BinaryOp,
        lhs: &Expr,
        rhs: &Expr,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        match op {
            BinaryOp::Coalesce => {
                // `opt ?? fallback`: lhs is `T?`, rhs is `T`, result is `T`.
                let exp_lhs = expected.map(|t| Ty::optional(t.clone()));
                let hl = self.check_expr(lhs, exp_lhs.as_ref());
                let inner = self.unwrap_optional_ty(&hl.ty, lhs.span);
                let hr = self.check_value(rhs, Some(&inner));
                self.check_assignable(&inner, &hr.ty, rhs.span, "nil-coalescing fallback");
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl),
                        rhs: Box::new(hr),
                    },
                    ty: inner,
                    span,
                };
            }
            BinaryOp::And | BinaryOp::Or => {
                let hl = self.check_expr(lhs, Some(&Ty::Bool));
                let hr = self.check_expr(rhs, Some(&Ty::Bool));
                self.check_assignable(&Ty::Bool, &hl.ty, lhs.span, "logical operand");
                self.check_assignable(&Ty::Bool, &hr.ty, rhs.span, "logical operand");
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl),
                        rhs: Box::new(hr),
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            BinaryOp::RangeHalfOpen | BinaryOp::RangeClosed => {
                let hl = self.check_expr(lhs, Some(&Ty::int()));
                let hr = self.check_expr(rhs, Some(&hl.ty));
                self.check_assignable(&hl.ty, &hr.ty, rhs.span, "range upper bound");
                let wk = if op == BinaryOp::RangeHalfOpen {
                    WellKnown::Range
                } else {
                    WellKnown::ClosedRange
                };
                return HirExpr {
                    kind: HirExprKind::Binary {
                        op,
                        lhs: Box::new(hl.clone()),
                        rhs: Box::new(hr),
                    },
                    ty: Ty::well_known_opaque(wk, vec![hl.ty]),
                    span,
                };
            }
            BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::Gt
            | BinaryOp::Ge => {
                return self.check_comparison(op, lhs, rhs, span);
            }
            _ => {}
        }

        // Arithmetic & string concatenation (`+`)
        let before = self.bag.diagnostics().len();
        let hl = self.check_expr(lhs, expected);
        let hr = self.check_expr(rhs, Some(&hl.ty));
        let ty = if hl.ty.is_error()
            || hr.ty.is_error()
            || self.invalid_array_operands(&hl.ty, before)
        {
            Ty::Error
        } else if hl.ty == hr.ty && supports_arithmetic(op, &hl.ty) {
            hl.ty.clone()
        } else if let Some(help) = array_addition_help(op, &hl.ty, &hr.ty) {
            self.bag.emit(
                Diagnostic::error("arrays do not support `+`")
                    .with_code("E0356")
                    .with_primary_label(span, "appending returns a new array")
                    .with_help(help),
            );
            Ty::Error
        } else if hl.ty == Ty::Float64 && hr.ty == Ty::Float64 {
            self.bag.emit(
                Diagnostic::error("this operator requires integer operands")
                    .with_code("E0356")
                    .with_primary_label(
                        span,
                        "`Float64` supports arithmetic with `+`, `-`, `*` and `/`",
                    ),
            );
            Ty::Error
        } else if hl.ty == hr.ty {
            self.bag.emit(
                Diagnostic::error(format!(
                    "this operator is not defined for `{}`",
                    self.ctx.display_ty(&hl.ty)
                ))
                .with_code("E0356")
                .with_primary_label(span, "unsupported operation on this type"),
            );
            Ty::Error
        } else {
            self.bag.emit(
                Diagnostic::error(format!(
                    "mismatched operand types `{}` and `{}` for binary operator",
                    self.ctx.display_ty(&hl.ty),
                    self.ctx.display_ty(&hr.ty)
                ))
                .with_code("E0356")
                .with_primary_label(
                    span,
                    "operand types must match exactly (no implicit numeric conversions)",
                ),
            );
            Ty::Error
        };

        HirExpr {
            kind: HirExprKind::Binary {
                op,
                lhs: Box::new(hl),
                rhs: Box::new(hr),
            },
            ty,
            span,
        }
    }

    /// A type before the dot, local or from a module, including `Self`, an
    /// explicit type application or a specialized alias.
    fn type_receiver<'e>(&mut self, receiver: &'e Expr) -> Option<TypeReceiver<'e>> {
        let (base, type_args) = match &receiver.kind {
            ExprKind::TypeApply { target, type_args } => (target.as_ref(), type_args.as_slice()),
            _ => (receiver, &[][..]),
        };
        let (requested, visible) = match &base.kind {
            ExprKind::SelfType => (self.self_ty.as_ref()?.nominal_def()?, true),
            ExprKind::Ident(name) if self.lookup_local(&name.name).is_none() => {
                (self.lookup_type_def_unqualified(name)?, true)
            }
            ExprKind::FieldAccess { receiver, field } => {
                let ExprKind::Ident(name) = &receiver.kind else {
                    return None;
                };
                if self.lookup_local(&name.name).is_some() {
                    return None;
                }
                let module = self.imported_module(name)?;
                let id = *self.ctx.modules.get(&module)?.types.get(&field.name)?;
                (
                    id,
                    module == self.module_id || self.ctx.defs[&id].vis.is_pub(),
                )
            }
            _ => return None,
        };
        let def = self
            .ctx
            .type_aliases
            .get(&requested)
            .map_or(Some(requested), |alias| alias.target.nominal_def())?;
        Some(TypeReceiver {
            base,
            type_args,
            requested,
            def,
            visible,
        })
    }

    fn reject_private_receiver(&mut self, receiver: &TypeReceiver<'_>) -> bool {
        if !receiver.visible {
            self.bag.emit(
                Diagnostic::error(format!(
                    "type `{}` is private",
                    self.ctx.def_name(receiver.requested)
                ))
                .with_code("E0216")
                .with_primary_label(receiver.base.span, "private type"),
            );
        }
        !receiver.visible
    }

    /// `Type.case` without parentheses.
    fn enum_unit_reference(
        &mut self,
        receiver: &TypeReceiver<'_>,
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<HirExpr> {
        let &TypeReceiver {
            base,
            type_args,
            requested,
            def,
            ..
        } = receiver;
        let case = self
            .ctx
            .enums
            .get(&def)?
            .cases
            .iter()
            .find(|c| c.name == field.name)?;
        let case = case.clone();
        let tag = case.tag;
        if self.reject_private_receiver(receiver) {
            return Some(HirExpr::error(span));
        }
        self.check_enum_unit(&case, span);
        let mut args = self.resolve_types(type_args);
        if let Some(target) = self.call_alias_target(requested, &args, span) {
            let Some((_, fixed)) = Self::nominal_parts(target) else {
                return Some(HirExpr::error(span));
            };
            args = fixed;
        }
        if matches!(base.kind, ExprKind::SelfType) {
            // `Self` has the arguments of the `impl`.
            let own = self.self_ty.clone().and_then(Self::nominal_parts);
            args = own.map(|(_, args)| args).unwrap_or_default();
        }
        let name = self.ctx.def_name(def);
        let params = self.ctx.nominal_generics(def).to_vec();
        if !self.check_explicit_type_arg_arity(&name, params.len(), args.len(), span) {
            return Some(HirExpr::error(span));
        }
        if args.is_empty() && !params.is_empty() {
            let Some(known) = self.expected_arguments(def, expected) else {
                self.uninferred_case(&name, &params, &HashMap::new(), &field.name, span);
                return Some(HirExpr::error(span));
            };
            args = known;
        }
        self.check_generic_param_bounds(&name, &params, &args, span);
        let ty = results::enum_type(def, args);
        Some(HirExpr {
            kind: HirExprKind::EnumUnit { enum_def: def, tag },
            ty,
            span,
        })
    }

    fn integer_limit(&mut self, receiver: &Expr, field: &ast::Ident) -> Option<(IntKind, i128)> {
        let base = match &receiver.kind {
            ExprKind::FieldAccess { receiver, .. } => receiver,
            _ => receiver,
        };
        let ExprKind::Ident(name) = &base.kind else {
            return None;
        };
        if self.lookup_local(&name.name).is_some() || self.type_params.ids.contains_key(&name.name)
        {
            return None;
        }
        integer_limit(self.ctx, self.module_id, receiver, field)
    }

    fn check_field_access(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if let Some((kind, value)) = self.integer_limit(receiver, field) {
            return HirExpr {
                kind: HirExprKind::IntLit { value, kind },
                ty: Ty::Int(kind),
                span,
            };
        }
        // Check if receiver is a module qualifier (`scores.value`, `math.abs`) or enum qualifier (`Lookup.absent`)!
        if let ExprKind::Ident(ident) = &receiver.kind
            && self.lookup_local(&ident.name).is_none()
            && let Some(tmid) = self.imported_module(ident)
        {
            // Module-qualified module `let`
            if let Some(&ml_id) = self
                .ctx
                .modules
                .get(&tmid)
                .and_then(|m| m.values.get(&field.name))
            {
                let info = &self.ctx.module_lets[&ml_id];
                if tmid != self.module_id && !info.vis.is_pub() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "binding `{}.{}` is private",
                            ident.name, field.name
                        ))
                        .with_code("E0339")
                        .with_primary_label(field.span, "private module binding"),
                    );
                }
                return HirExpr {
                    kind: HirExprKind::ModuleLet(ml_id),
                    ty: info.ty.clone(),
                    span,
                };
            }
            // Module-qualified bare function value reference (`math.abs`, `strings.isAscii`)
            if let Some(defs) = self
                .ctx
                .modules
                .get(&tmid)
                .and_then(|m| m.funcs_by_base.get(&field.name))
                && defs.len() == 1
            {
                let fdef = defs[0];
                let sig = &self.ctx.funcs[&fdef];
                if tmid != self.module_id && !sig.vis.is_pub() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "function `{}.{}` is private to module `{}`",
                            ident.name, field.name, ident.name
                        ))
                        .with_code("E0234")
                        .with_primary_label(field.span, "private function"),
                    );
                    return HirExpr::error(span);
                }
                return self.function_reference(fdef, None, expected, span);
            }
        }
        if let Some(owner) = self.type_receiver(receiver) {
            let found = self
                .enum_unit_reference(&owner, field, expected, span)
                .or_else(|| self.static_let_reference(&owner, field, span));
            if let Some(found) = found {
                return found;
            }
        }
        if let Some(error) = self.unusable_member(receiver, field, None, expected, span) {
            return error;
        }

        let rec = self.check_expr(receiver, None);
        let rec_ty = self.where_env.normalize(self.ctx, &rec.ty);

        self.check_property(rec, rec_ty, field, expected, span)
    }

    fn check_index(&mut self, receiver: &Expr, index: &Expr, span: Span) -> HirExpr {
        let rec = self.check_expr(receiver, None);
        let rec_ty = self.where_env.normalize(self.ctx, &rec.ty);
        match rec_ty {
            Ty::Array(elem) => {
                let idx = self.check_expr(index, Some(&Ty::int()));
                self.check_assignable(&Ty::int(), &idx.ty, index.span, "array index");
                HirExpr {
                    kind: HirExprKind::Index {
                        receiver: Box::new(rec),
                        index: Box::new(idx),
                        is_dict: false,
                    },
                    ty: *elem,
                    span,
                }
            }
            Ty::Dict(k, v) => {
                let idx = self.check_expr(index, Some(&k));
                self.check_assignable(&k, &idx.ty, index.span, "dictionary key");
                // Dictionary lookup ALWAYS returns `V?` (`guide/src/basics.md`)!
                HirExpr {
                    kind: HirExprKind::Index {
                        receiver: Box::new(rec),
                        index: Box::new(idx),
                        is_dict: true,
                    },
                    ty: Ty::optional(*v),
                    span,
                }
            }
            Ty::Opaque { def, .. } if def == WellKnown::Utf8View.def_id() => {
                let idx = self.check_expr(index, Some(&Ty::int()));
                self.check_assignable(&Ty::int(), &idx.ty, index.span, "byte index");
                HirExpr {
                    kind: HirExprKind::Index {
                        receiver: Box::new(rec),
                        index: Box::new(idx),
                        is_dict: false,
                    },
                    ty: Ty::u8(),
                    span,
                }
            }
            Ty::String => {
                self.bag.emit(
                    Diagnostic::error("cannot index `String` with an integer or range subscript")
                        .with_code("E0342")
                        .with_primary_label(span, "integer indexing on `String` is forbidden")
                        .with_help("use `text.utf8.firstIndex(of:)` to locate a byte, `text.slice(utf8: range)` to extract text, or `text.first(where:)` to find a character"),
                );
                HirExpr::error(span)
            }
            Ty::Error => HirExpr::error(span),
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "type `{}` does not support subscript indexing",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0342")
                    .with_primary_label(span, "cannot index this type"),
                );
                HirExpr::error(span)
            }
        }
    }

    fn check_propagate_result(&mut self, operand_ty: &Ty, span: Span) -> Ty {
        let norm = self.where_env.normalize(self.ctx, operand_ty);
        match &norm {
            Ty::Result { ok, err } => {
                match &self.ret_ty {
                    Ty::Result {
                        err: expected_err, ..
                    } => {
                        let exp_e = (**expected_err).clone();
                        self.check_assignable(&exp_e, err, span, "propagated error");
                    }
                    Ty::Error => {}
                    Ty::Infer(_) => {
                        let result = self.ctx.display_ty(&norm);
                        self.bag.emit(
                            Diagnostic::error(
                                "cannot use `?` in a closure whose result type is not known",
                            )
                            .with_code("E0361")
                            .with_primary_label(span, "this returns early from the closure")
                            .with_help(format!(
                                "write the result type before `in`, as in `{{ {} -> {result} in ... }}`",
                                self.closure_params
                            )),
                        );
                        // The other returns of this closure have no context either.
                        self.ret_ty = Ty::Error;
                    }
                    other => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "cannot use `?` in a function returning `{}` (expected `Result<_, _>`)",
                                self.ctx.display_ty(other)
                            ))
                            .with_code("E0361")
                            .with_primary_label(span, "enclosing function does not return a `Result`"),
                        );
                    }
                }
                (**ok).clone()
            }
            Ty::Optional(_) => {
                self.bag.emit(
                    Diagnostic::error(
                        "postfix `?` only propagates `Result<T, E>`, not optional `T?`",
                    )
                    .with_code("E0362")
                    .with_primary_label(span, "cannot apply `?` to an optional")
                    .with_help("use `guard let`, `if let`, `??`, or `?.` for optionals"),
                );
                Ty::Error
            }
            Ty::Error => Ty::Error,
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "postfix `?` requires a `Result<T, E>`, found `{}`",
                        self.ctx.display_ty(other)
                    ))
                    .with_code("E0362")
                    .with_primary_label(span, "expected `Result`")
                    .with_help("`?` returns an error early. To choose between two values, write `if ok { a } else { b }`"),
                );
                Ty::Error
            }
        }
    }

    fn check_closure(
        &mut self,
        params: &[ast::ClosureParam],
        ret_ty_ast: Option<&ast::TypeExpr>,
        body: &Block,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let (exp_params, exp_ret) = match expected {
            Some(Ty::Fn {
                params: ep, ret, ..
            }) => (Some(ep.as_slice()), Some(ret.as_ref())),
            _ => (None, None),
        };

        let saved_in_loop = self.in_loop;
        self.in_loop = false;

        let capture_start = self.locals.len();
        self.closure_capture_frames
            .push((capture_start, Vec::new()));
        self.scopes.push(HashMap::new());

        let mut hir_params = Vec::with_capacity(params.len());
        let mut param_tys = Vec::with_capacity(params.len());
        for (i, cp) in params.iter().enumerate() {
            let pty = if let Some(te) = &cp.ty {
                self.resolve_type(te)
            } else if let Some(eps) = exp_params
                && let Some(t) = self.concrete_hint(eps.get(i))
            {
                t.clone()
            } else {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot infer the type of closure parameter `{}`",
                        cp.name.name
                    ))
                    .with_code("E0367")
                    .with_primary_label(
                        cp.span,
                        "add a parameter type or give the closure a function type",
                    ),
                );
                Ty::Error
            };
            let local = self.declare(&cp.name.name, pty.clone(), cp.span);
            local.is_param = true;
            let loc = local.id;
            param_tys.push(pty.clone());
            hir_params.push(HirParam {
                local_id: loc,
                ext_label: None,
                int_name: cp.name.name.clone(),
                ty: pty,
                is_sending: false,
                move_origin: None,
                is_variadic: false,
                has_default: false,
                default_const: None,
                span: cp.span,
            });
        }

        // Also handle implicit omitted `Void` parameter in `scoped(acquire: self.acquire) { ... }` (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`)!
        if params.is_empty()
            && let Some(eps) = exp_params
            && eps.len() == 1
            && eps[0] == Ty::Void
        {
            param_tys.push(Ty::Void);
        }

        let explicit_ret = ret_ty_ast.map(|te| self.resolve_type(te));
        let header = self.closure_header(params, &param_tys);
        let outer_params = std::mem::replace(&mut self.closure_params, header);
        let (hbody, inferred_ret) = self.check_closure_body(body, explicit_ret, exp_ret);
        self.closure_params = outer_params;

        self.scopes.pop();
        let (_, captures) = self
            .closure_capture_frames
            .pop()
            .unwrap_or((capture_start, Vec::new()));
        let closure_locals: Vec<HirLocal> = self.locals[capture_start..].to_vec();

        self.in_loop = saved_in_loop;

        let cid = ClosureId::new(self.next_closure);
        self.next_closure += 1;
        let fn_ty = Ty::func(param_tys, inferred_ret.clone());

        HirExpr {
            kind: HirExprKind::Closure {
                id: cid,
                params: hir_params,
                ret_ty: inferred_ret,
                locals: closure_locals,
                captures,
                body: hbody,
                escapes: false,
                crosses_task: false,
                forced_par_joins: Vec::new(),
            },
            ty: fn_ty,
            span,
        }
    }

    /// Names alone, or names and types in parentheses.
    fn closure_header(&self, params: &[ast::ClosureParam], types: &[Ty]) -> String {
        let typed = params.iter().any(|p| p.ty.is_some());
        let names: Vec<String> = params
            .iter()
            .zip(types)
            .map(|(p, ty)| match p.ty {
                Some(_) => format!("{}: {}", p.name.name, self.ctx.display_ty(ty)),
                None => p.name.name.clone(),
            })
            .collect();
        let names = names.join(", ");
        if typed || params.is_empty() {
            format!("({names})")
        } else {
            names
        }
    }

    /// A reference and a labeled selector produce the same callable once
    /// overload resolution has identified a declaration. Bind the receiver
    /// before inferring any method-level parameters from the expected type.
    fn function_reference(
        &mut self,
        def_id: DefId,
        receiver: Option<(HirExpr, Ty, Span)>,
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&def_id].clone();
        if receiver.is_none() && sig.module_id != self.module_id {
            self.ctx.note_import(self.module_id, sig.module_id, span);
        }
        let mut subst = HashMap::new();
        let self_ty = receiver.as_ref().map(|(_, ty, _)| ty);
        if let Some((_, ty, name_span)) = &receiver {
            if sig.module_id != self.module_id && !sig.vis.is_pub() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "method `{}` on `{}` is private",
                        sig.callable_key,
                        self.ctx.display_ty(ty),
                    ))
                    .with_code("E0339")
                    .with_primary_label(*name_span, "private method"),
                );
            }
            if let Some(owner) = &sig.owner_ty {
                self.unify_into_subst(owner, ty, &mut subst);
            }
        }
        let signature = Ty::Fn {
            params: sig.params.iter().map(|p| p.ty.clone()).collect(),
            ret: Box::new(sig.ret_ty.clone()),
            param_sending: sig.params.iter().map(|p| p.is_sending).collect(),
            ret_sending: sig.ret_sending,
            is_send: false,
        };
        if !sig.generics.is_empty()
            && let Some(expected) = expected
        {
            self.unify_into_subst(&signature, expected, &mut subst);
        }
        let type_args = self.validate_callable(&sig, &subst, self_ty, span);
        let ty = self
            .where_env
            .normalize(self.ctx, &signature.substitute(&subst, self_ty));
        HirExpr {
            kind: HirExprKind::FuncRef {
                def_id,
                receiver: receiver.map(|(value, _, _)| Box::new(value)),
                type_args,
            },
            ty,
            span,
        }
    }

    fn check_method_selector(
        &mut self,
        receiver: Option<&Expr>,
        name: &ast::Ident,
        labels: &[SelectorLabel],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let label_opts: Vec<Option<String>> = labels
            .iter()
            .map(|l| match l {
                SelectorLabel::Unnamed(_) => None,
                SelectorLabel::Named(id) => Some(id.name.clone()),
            })
            .collect();

        if let Some(rec_expr) = receiver {
            if let Some(error) =
                self.unusable_member(rec_expr, name, Some(&label_opts), expected, span)
            {
                return error;
            }
            let hrec = self.check_expr(rec_expr, None);
            let rec_ty = self.where_env.normalize(self.ctx, &hrec.ty);
            if name.name == "drop"
                && satisfies_trait(self.ctx, &rec_ty, WellKnown::Drop.def_id(), &self.where_env)
            {
                self.bag.emit(
                    Diagnostic::error("cannot take `Drop.drop` as a bound method")
                        .with_code("E0276")
                        .with_primary_label(span, "only the runtime may call `Drop.drop()`"),
                );
                return HirExpr::error(span);
            }
            if let Some(nom) = rec_ty.nominal_def()
                && let Some(methods) = self.ctx.inherent_methods.get(&nom)
            {
                let matching_base: Vec<DefId> = methods
                    .iter()
                    .copied()
                    .filter(|&m| {
                        !self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == name.name
                    })
                    .collect();
                if let Some(mdef) = resolve_selector_in_list(self.ctx, &matching_base, &label_opts)
                {
                    return self.function_reference(
                        mdef,
                        Some((hrec, rec_ty, name.span)),
                        expected,
                        span,
                    );
                }
            }
        } else {
            // Unqualified function selector such as `scoped(_:onExit:)`!
            let cands = self.functions_named(&name.name);
            if let Some(fdef) = resolve_selector_in_list(self.ctx, &cands, &label_opts) {
                return self.function_reference(fdef, None, expected, span);
            }
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "cannot resolve selector `{}`",
                CallableKey::new(&name.name, label_opts)
            ))
            .with_code("E0357")
            .with_primary_label(span, "no matching function or method"),
        );
        HirExpr::error(span)
    }

    fn check_call_arg(&mut self, arg: &CallArg, expected: Option<&Ty>) -> HirExpr {
        let mut value = self.check_expr(&arg.value, expected);
        if let Some(marker) = arg.move_span {
            if let HirExprKind::Local(local) = value.kind
                && self.locals.get(local.index()).is_some_and(|l| !l.is_self)
            {
                self.record_capture(local, false, true, marker);
                value.kind = HirExprKind::Move {
                    local,
                    marker,
                    aliases: Vec::new(),
                };
            } else if !value.ty.is_error() {
                self.bag.emit(
                    Diagnostic::error("`move` requires a whole local binding or parameter")
                        .with_code("E0414")
                        .with_primary_label(
                            arg.value.span,
                            "this value cannot be moved independently",
                        )
                        .with_secondary_label(marker, "ownership transfer requested here"),
                );
            }
        }
        self.convert(value, expected)
    }

    fn check_call(
        &mut self,
        callee: &Expr,
        type_args_ast: &[ast::TypeExpr],
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let arg_labels: Vec<Option<String>> = args
            .iter()
            .map(|a| a.label.as_ref().map(|l| l.name.clone()))
            .collect();
        let explicit_type_args: Vec<Ty> = self.resolve_types(type_args_ast);

        // Case A: Contextual leading-dot enum constructor `.ok(42)`, `.err(.invalidRange)`, `.some(x)`!
        if let ExprKind::ImplicitMember(member) = &callee.kind {
            return self.check_contextual_enum_call(member, args, expected, span);
        }

        // Case B: Optional chained method call `child.parent?.refresh()`!
        if let ExprKind::OptionalChain {
            receiver,
            member: OptionalMember::Field(method_ident),
        } = &callee.kind
        {
            return self.check_optional_chain_call(
                receiver,
                method_ident,
                &explicit_type_args,
                args,
                &arg_labels,
                expected,
                span,
            );
        }

        // Case C: Member / qualified / static call `lhs.name(args)`!
        if let ExprKind::FieldAccess { receiver, field } = &callee.kind {
            let call = MemberCall {
                member: field,
                type_args: &explicit_type_args,
                args,
                labels: &arg_labels,
                expected,
                span,
            };
            // C1. Module-qualified call: `scores.readScore(for: 7)`, `geometry.Point(x: 3, y: 4)`, `json.encode(p)`!
            if let ExprKind::Ident(mod_ident) = &receiver.kind
                && self.lookup_local(&mod_ident.name).is_none()
                && let Some(target_mid) = self.imported_module(mod_ident)
            {
                // Check if `mod.Type(...)` constructor call!
                if let Some(&tdef) = self
                    .ctx
                    .modules
                    .get(&target_mid)
                    .and_then(|m| m.types.get(&field.name))
                {
                    if self.reject_private_type(target_mid, tdef, mod_ident, field) {
                        return HirExpr::error(span);
                    }
                    return self.check_type_construction(
                        tdef,
                        &explicit_type_args,
                        args,
                        &arg_labels,
                        expected,
                        span,
                    );
                }
                // Otherwise module-qualified free function call!
                return match resolve_qualified_call(
                    self.ctx,
                    self.module_id,
                    target_mid,
                    &mod_ident.name,
                    &field.name,
                    &arg_labels,
                    span,
                    args,
                    self.bag,
                ) {
                    FreeCallResolution::Resolved {
                        def_id,
                        param_mapping,
                    } => self.check_resolved_fn_call(
                        def_id,
                        None,
                        &explicit_type_args,
                        args,
                        &param_mapping,
                        CallContext::Direct(expected),
                        span,
                    ),
                    FreeCallResolution::Error => HirExpr::error(span),
                };
            }

            // C2. Static method or enum constructor on a module-qualified type `geometry.Interval.create(...)`
            // or generic module-qualified type `collections.Either<Int, String>.left(1)`!
            let (base, base_args) = match &receiver.kind {
                ExprKind::TypeApply { target, type_args } => (&**target, Some(type_args)),
                _ => (&**receiver, None),
            };
            if let Some(found) = self.qualified_type(base) {
                let Ok(tdef) = found else {
                    return HirExpr::error(span);
                };
                let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                return self.check_static_or_enum_call(tdef, &recv_targs, call);
            }

            // `Self.make(...)` names the implementing type.
            if matches!(receiver.kind, ExprKind::SelfType) {
                return self.check_self_call(call);
            }

            // C3. Static method on generic type parameter `T.decode(from: reader)` (`guide/src/traits-and-generics.md#static-trait-methods`)!
            if let ExprKind::Ident(tp_ident) = &receiver.kind
                && self.lookup_local(&tp_ident.name).is_none()
                && let Some(&tp_id) = self.type_params.ids.get(&tp_ident.name)
            {
                return self.check_generic_static_trait_call(tp_id, &tp_ident.name, call);
            }

            // C4a. Built-in static calls on primitive/container types (`Set.from(...)`, `Int.defaultValue()`, `String.decode(from:)`, etc.)
            if let ExprKind::Ident(ty_ident) = &base.kind
                && self.lookup_local(&ty_ident.name).is_none()
            {
                let is_container = matches!(
                    ty_ident.name.as_str(),
                    "Set" | "Array" | "Dictionary" | "Map"
                );
                if base_args.is_none() || is_container {
                    let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                    if let Some(res) =
                        self.try_builtin_type_static_call(&ty_ident.name, &recv_targs, call)
                    {
                        return res;
                    }
                }
                // C4b. Static method or enum constructor on a nominal type `Port.parse(443)`, `Job.pending(buf)`, `File.open(p)`!
                if let Some(tdef) = self.lookup_type_def_unqualified(ty_ident) {
                    let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                    return self.check_static_or_enum_call(tdef, &recv_targs, call);
                }
                if base_args.is_none() || is_container {
                    let recv_targs = self.resolve_types(base_args.map_or(&[], Vec::as_slice));
                    if let Some(found) =
                        self.try_builtin_type_trait_call(&ty_ident.name, &recv_targs, call)
                    {
                        return found;
                    }
                }
            }

            // C5. Unimported stdlib module call (`streams.merge(...)`, `time.Duration.seconds(5)`,
            // or `sync.ConcurrentSet<String>.new()` without `import`)!
            let unimported_rec = match &receiver.kind {
                ExprKind::TypeApply { target, .. } => target.as_ref(),
                _ => receiver,
            };
            let unimported_std_mod = match &unimported_rec.kind {
                ExprKind::Ident(mod_ident) => Some(mod_ident),
                ExprKind::FieldAccess {
                    receiver: mod_rec, ..
                } => match &mod_rec.kind {
                    ExprKind::Ident(mod_ident) => Some(mod_ident),
                    _ => None,
                },
                _ => None,
            };
            if let Some(mod_ident) = unimported_std_mod
                && self.lookup_local(&mod_ident.name).is_none()
                && self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.values.get(&mod_ident.name))
                    .is_none()
                && !self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .is_some_and(|m| m.imported_names.contains_key(&mod_ident.name))
            {
                if let Some(diag) =
                    self.ctx
                        .test_import_error(self.module_id, &mod_ident.name, mod_ident.span)
                {
                    self.bag.emit(diag);
                    return HirExpr::error(span);
                }
                if crate::module_loader::stdlib_module_id(&mod_ident.name).is_some() {
                    self.bag.emit(
                        Diagnostic::error(format!("module `{}` is not imported", mod_ident.name))
                            .with_code("E0214")
                            .with_primary_label(
                                span,
                                format!("`{}` must be imported before use", mod_ident.name),
                            )
                            .with_help(format!(
                                "add `import {}` at the top of this file",
                                mod_ident.name
                            )),
                    );
                    return HirExpr::error(span);
                }
            }

            // C6. Instance method call `receiver.method(args)`!
            let hrec = self.check_expr(receiver, None);
            return self.check_instance_method_call(
                hrec,
                field,
                &explicit_type_args,
                args,
                &arg_labels,
                CallContext::Direct(expected),
                span,
            );
        }

        // Case D: Unqualified identifier call `foo(args)` — could be:
        // 1. Local closure / function variable (`work(value)`, `run()`)
        // 2. Numeric conversion (`Int(x)`, `UInt8(x)`)
        // 3. Type constructor (`Point(x: 3, y: 4)`, `Atomic(0)`, `Service<ProfileCache>()`, `Never()`)
        // 4. Local or prelude free function (`add(19, 23)`, `print(42)`, `scoped { ... } onExit: { ... }`)
        if let ExprKind::Ident(ident) = &callee.kind {
            if self.lookup_local(&ident.name).is_some() {
                let fn_expr = self.check_expr(callee, None);
                return self.check_indirect_call(
                    fn_expr,
                    explicit_type_args.len(),
                    args,
                    &arg_labels,
                    span,
                );
            }
            if let Some(ty) = IntKind::from_name(&ident.name)
                .map(Ty::Int)
                .or_else(|| (ident.name == "Float64").then_some(Ty::Float64))
            {
                return self.check_numeric_conversion(ty, args, span);
            }
            if ident.name == "Set" {
                return self.check_set_ctor(&explicit_type_args, args, expected, span);
            }
            if ident.name == "Never" {
                self.bag.emit(
                    Diagnostic::error("`Never` has no cases and cannot be constructed")
                        .with_code("E0363")
                        .with_primary_label(span, "`Never()` is invalid"),
                );
                return HirExpr::error(span);
            }
            if let Some(tdef) = self.lookup_type_def_unqualified(ident) {
                return self.check_type_construction(
                    tdef,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    expected,
                    span,
                );
            }
            return match resolve_unqualified_call(
                self.ctx,
                self.module_id,
                &ident.name,
                &arg_labels,
                span,
                args,
                self.bag,
            ) {
                FreeCallResolution::Resolved {
                    def_id,
                    param_mapping,
                } => self.check_resolved_fn_call(
                    def_id,
                    None,
                    &explicit_type_args,
                    args,
                    &param_mapping,
                    CallContext::Direct(expected),
                    span,
                ),
                FreeCallResolution::Error => HirExpr::error(span),
            };
        }

        // Case E: `Service<ProfileCache>()`, `Set<Int>()`, `Map<String, Int>()`, `pkg.Box<Int>(...)`
        // parsed as `Call { callee: TypeApply { ... }, ... }`.
        if let ExprKind::TypeApply { target, type_args } = &callee.kind {
            let targs: Vec<Ty> = self.resolve_types(type_args);
            if let Some(found) = self.qualified_type(target) {
                let Ok(tdef) = found else {
                    return HirExpr::error(span);
                };
                return self.check_type_construction(
                    tdef,
                    &targs,
                    args,
                    &arg_labels,
                    expected,
                    span,
                );
            }
            if let ExprKind::Ident(ident) = &target.kind {
                if ident.name == "Set" {
                    return self.check_set_ctor(&targs, args, expected, span);
                }
                if matches!(ident.name.as_str(), "Dictionary" | "Map") && args.is_empty() {
                    let k = targs.first().cloned().unwrap_or(Ty::Error);
                    let v = targs.get(1).cloned().unwrap_or(Ty::Error);
                    return HirExpr {
                        kind: HirExprKind::DictLit(vec![]),
                        ty: Ty::dict(k, v),
                        span,
                    };
                }
                if ident.name == "Array" && args.is_empty() {
                    let elem = targs.first().cloned().unwrap_or(Ty::Error);
                    return HirExpr {
                        kind: HirExprKind::ArrayLit(vec![]),
                        ty: Ty::array(elem),
                        span,
                    };
                }
                if let Some(tdef) = self.lookup_type_def_unqualified(ident) {
                    return self.check_type_construction(
                        tdef,
                        &targs,
                        args,
                        &arg_labels,
                        expected,
                        span,
                    );
                }
            }
        }

        // Case F: General indirect call `(getClosure())(args)`
        let fn_expr = self.check_expr(callee, None);
        self.check_indirect_call(fn_expr, explicit_type_args.len(), args, &arg_labels, span)
    }

    /// The type that `module.Type` names, or an error after reporting that it
    /// is private. Other expressions have no result.
    fn qualified_type(&mut self, expr: &Expr) -> Option<Result<DefId, Reported>> {
        let ExprKind::FieldAccess { receiver, field } = &expr.kind else {
            return None;
        };
        let ExprKind::Ident(module) = &receiver.kind else {
            return None;
        };
        if self.lookup_local(&module.name).is_some() {
            return None;
        }
        let id = self.imported_module(module)?;
        let def = *self.ctx.modules.get(&id)?.types.get(&field.name)?;
        let private = self.reject_private_type(id, def, module, field);
        Some(if private { Err(Reported) } else { Ok(def) })
    }

    fn reject_private_type(
        &mut self,
        module: ModuleId,
        def: DefId,
        qualifier: &ast::Ident,
        name: &ast::Ident,
    ) -> bool {
        let private = module != self.module_id && !self.ctx.defs[&def].vis.is_pub();
        if private {
            self.bag.emit(
                Diagnostic::error(format!(
                    "type `{}.{}` is private",
                    qualifier.name, name.name
                ))
                .with_code("E0216")
                .with_primary_label(name.span, "private type"),
            );
        }
        private
    }

    /// Callers have already ruled out a shadowing local binding.
    fn imported_module(&mut self, ident: &ast::Ident) -> Option<ModuleId> {
        let target = *self
            .ctx
            .modules
            .get(&self.module_id)?
            .imported_names
            .get(&ident.name)?;
        self.ctx.note_import(self.module_id, target, ident.span);
        Some(target)
    }

    fn lookup_type_def_unqualified(&mut self, ident: &ast::Ident) -> Option<DefId> {
        let name = ident.name.as_str();
        if let Some(&id) = self
            .ctx
            .modules
            .get(&self.module_id)
            .and_then(|m| m.types.get(name))
        {
            return Some(id);
        }
        if let Some(&id) = self
            .ctx
            .modules
            .get(&ModuleId::PRELUDE)
            .and_then(|m| m.types.get(name))
        {
            if let Some(m) = self.ctx.modules.get_mut(&self.module_id) {
                m.consulted_prelude.insert(name.to_string());
            }
            return Some(id);
        }
        if let Ok(Some(id)) = self.ctx.lookup_imported_std_type(self.module_id, name) {
            self.ctx.note_imported_type(self.module_id, id, ident.span);
            return Some(id);
        }
        None
    }

    /// A bare case (`None`) must be a unit variant. Parenthesized payloads
    /// have the same arity and label rules with or without a type qualifier.
    /// A case without parentheses names no values, not even defaults.
    fn check_enum_unit(&mut self, case: &HirEnumCase, span: Span) {
        let count = case.payload.len();
        if count == 0 {
            return;
        }
        let mut error = Diagnostic::error(format!(
            "enum case `.{}` requires {count} payload argument(s)",
            case.name
        ))
        .with_code("E0351")
        .with_primary_label(span, "missing payload arguments");
        if (0..count).all(|i| case.default_at(i).is_some()) {
            error = error.with_help(format!(
                "write `.{}()` to use the defaults of its values",
                case.name
            ));
        }
        self.bag.emit(error);
    }

    /// The value that each argument gives. After an error, the arguments
    /// keep their places, so that their types can still be checked.
    fn match_enum_arguments(
        &mut self,
        case: &HirEnumCase,
        args: &[CallArg],
        span: Span,
    ) -> Vec<usize> {
        let labels: Vec<_> = args
            .iter()
            .map(|a| a.label.as_ref().map(|l| l.name.clone()))
            .collect();
        let count = case.payload.len();
        let matched = match_arguments(
            count,
            |i| LabelSlot {
                label: case.labels.get(i).and_then(Option::as_deref),
                optional: case.default_at(i).is_some(),
                variadic: false,
            },
            |i| matches!(case.payload[i], Ty::Fn { .. }),
            &labels,
            args,
        );
        if let Some(mapping) = matched {
            return mapping;
        }
        let required = (0..count).filter(|&i| case.default_at(i).is_none()).count();
        if !(required..=count).contains(&args.len()) {
            let expected = if required == count {
                count.to_string()
            } else {
                format!("{required} to {count}")
            };
            self.bag.emit(
                Diagnostic::error(format!(
                    "enum case `.{}` expects {expected} argument(s), found {}",
                    case.name,
                    args.len()
                ))
                .with_code("E0351")
                .with_primary_label(span, "wrong number of payload arguments"),
            );
        }
        if required == count {
            self.check_enum_labels(&case.labels, args);
        } else if (required..=count).contains(&args.len()) {
            let shown: Vec<String> = (0..count)
                .map(|i| {
                    let label = case.labels.get(i).and_then(Option::as_deref);
                    let label = label.map_or_else(String::new, |l| format!("{l}: "));
                    let ty = self.ctx.display_ty(&case.payload[i]);
                    let default = case.default_at(i).map_or("", |_| " = ...");
                    format!("{label}{ty}{default}")
                })
                .collect();
            self.bag.emit(
                Diagnostic::error(format!(
                    "these arguments do not fit enum case `.{}`",
                    case.name
                ))
                .with_code("E0236")
                .with_primary_label(
                    span,
                    format!("expected `.{}({})`", case.name, shown.join(", ")),
                ),
            );
        }
        (0..args.len()).collect()
    }

    fn check_enum_labels(&mut self, labels: &[Option<String>], args: &[CallArg]) {
        for (i, arg) in args.iter().enumerate() {
            let expected = labels.get(i).and_then(Option::as_deref);
            let actual = arg.label.as_ref().map(|l| l.name.as_str());
            if expected == actual {
                continue;
            }
            let message = match expected {
                Some(name) => format!("expected argument label `{name}:` on enum case payload"),
                None => format!(
                    "unexpected argument label `{}:` on enum case payload",
                    actual.unwrap_or_default()
                ),
            };
            self.bag.emit(
                Diagnostic::error(message)
                    .with_code("E0236")
                    .with_primary_label(
                        arg.label.as_ref().map_or(arg.span, |l| l.span),
                        format!("incorrect label for argument {}", i + 1),
                    ),
            );
        }
    }

    /// Put the given values in their places and add the defaults. `types`
    /// are those of this use of the enum.
    fn complete_payload(
        &self,
        case: &HirEnumCase,
        types: &[Ty],
        mapping: &[usize],
        given: Vec<HirExpr>,
        span: Span,
    ) -> Vec<HirExpr> {
        if given.len() >= types.len() {
            return given;
        }
        let mut given = mapping.iter().copied().zip(given).peekable();
        types
            .iter()
            .enumerate()
            .map(|(i, ty)| match given.next_if(|(at, _)| *at == i) {
                Some((_, value)) => value,
                None => match case.default_at(i).and_then(|d| d.value.as_ref()) {
                    Some(value) => HirExpr::from_const(value, ty.clone(), span),
                    // Constants are checked before any default has a value.
                    // Their evaluation replaces this.
                    None => constants::missing_payload(ty.clone(), span),
                },
            })
            .collect()
    }

    fn check_contextual_enum_call(
        &mut self,
        member: &ast::Ident,
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let Some(exp) = expected.filter(|ty| self.has_hint(ty)) else {
            if self.ret_ty.is_error() && expected.is_some() {
                return HirExpr::error(span);
            }
            self.bag.emit(
                Diagnostic::error(format!(
                    "cannot infer enum type for `.{}(...)` without a contextual type",
                    member.name
                ))
                .with_code("E0350")
                .with_primary_label(
                    span,
                    format!(
                        "type context required to resolve `.{}` (e.g. `let x: Result<Int, Never> = .ok(42)`)",
                        member.name
                    ),
                ),
            );
            return HirExpr::error(span);
        };
        if exp.is_error() {
            return HirExpr::error(span);
        }

        // The enum's payload declaration preserves the link between a
        // nested literal such as `.item(nil)` and the type argument of Wrap<T>.
        if let Ty::Enum { def, args: types } = exp
            && self.has_optional_hint(exp)
            && let Some(info) = self.ctx.enums.get(def).cloned()
            && let Some(case) = info.cases.iter().find(|c| c.name == member.name)
        {
            let mapping = self.match_enum_arguments(case, args, span);
            let subst = bind_generics(&info.generics, types);
            return self.check_enum_arguments(&info, case, subst, args, &mapping, span);
        }

        // If `exp` is `Result<Infer, E>` or `Result<T, Infer>`, refine it from payload args!
        let mut resolved_exp = exp.clone();
        if let Some((enum_def, tag, payload_tys)) =
            self.resolve_enum_case(&resolved_exp, &member.name)
        {
            let Some(case) = self.enum_case(enum_def, tag) else {
                return HirExpr::error(span);
            };
            let mapping = self.match_enum_arguments(&case, args, span);
            let mut hargs = Vec::with_capacity(args.len());
            for (a, &i) in args.iter().zip(&mapping) {
                let p_exp = payload_tys.get(i).filter(|t| self.has_hint(t));
                let ha = self.check_call_arg(a, p_exp);
                if let Some(pt) = payload_tys.get(i) {
                    self.check_argument_fits(pt, &ha, a, "enum payload");
                    if let Some(slot) = results::payload(&mut resolved_exp, tag) {
                        results::refine(slot, &ha.ty);
                    }
                }
                hargs.push(ha);
            }
            let hargs = self.complete_payload(&case, &payload_tys, &mapping, hargs, span);
            return HirExpr::call(
                CallTarget::EnumVariant { enum_def, tag },
                hargs,
                resolved_exp,
                span,
            );
        }

        let shown = self.ctx.display_ty(exp);
        let mut error = Diagnostic::error(format!("type `{shown}` has no case `.{}`", member.name))
            .with_code("E0352")
            .with_primary_label(span, "unknown enum case");
        if let Some(fix) = self.wrap_case(exp, member, span) {
            error = error.with_suggestion(fix);
        }
        // A leading dot selects only cases, so name the type instead.
        if let Some(methods) = exp
            .nominal_def()
            .and_then(|def| self.ctx.inherent_methods.get(&def))
            && methods.iter().any(|method| {
                let sig = &self.ctx.funcs[method];
                sig.is_static && sig.name == member.name
            })
        {
            error = error.with_help(format!(
                "`{0}` is a static function; write `{shown}.{0}(...)`",
                member.name
            ));
        }
        self.bag.emit(error);
        HirExpr::error(span)
    }

    /// Constructor and static lookups use the declared owner, but keep
    /// arguments fixed or rearranged by an alias. Check the alias's own
    /// bounds before its type parameters disappear in expansion.
    fn call_alias_target(&mut self, id: DefId, args: &[Ty], span: Span) -> Option<Ty> {
        let alias = self.ctx.type_aliases.get(&id)?;
        let name = alias.name.clone();
        let params = alias.generics.clone();
        if args.is_empty() && !params.is_empty() && alias.target.nominal_def().is_some() {
            self.bag.emit(
                Diagnostic::error(format!("cannot infer type arguments for alias `{}`", name))
                    .with_code("E0367")
                    .with_primary_label(span, "supply the alias type arguments"),
            );
            return Some(Ty::Error);
        }
        if !self.check_explicit_type_arg_arity(&name, params.len(), args.len(), span) {
            return Some(Ty::Error);
        }
        self.check_generic_param_bounds(&name, &params, args, span);
        Some(crate::collect::instantiate_nominal(
            self.ctx,
            id,
            args.to_vec(),
            span,
            self.bag,
        ))
    }

    fn enum_case(&self, enum_def: DefId, tag: u32) -> Option<HirEnumCase> {
        let info = self.ctx.enums.get(&enum_def)?;
        info.cases.iter().find(|c| c.tag == tag).cloned()
    }

    fn nominal_parts(ty: Ty) -> Option<(DefId, Vec<Ty>)> {
        let def = ty.nominal_def()?;
        let args = match ty {
            Ty::Struct { args, .. }
            | Ty::Class { args, .. }
            | Ty::Enum { args, .. }
            | Ty::Opaque { args, .. } => args,
            Ty::Optional(value) => vec![*value],
            Ty::Result { ok, err } => vec![*ok, *err],
            _ => Vec::new(),
        };
        Some((def, args))
    }

    fn check_type_construction(
        &mut self,
        mut tdef: DefId,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let mut targs = type_args.to_vec();
        if let Some(expanded) = self.call_alias_target(tdef, type_args, span) {
            if expanded.is_error() {
                return HirExpr::error(span);
            }
            if matches!(expanded, Ty::Dict(_, _)) && args.is_empty() {
                return HirExpr {
                    kind: HirExprKind::DictLit(vec![]),
                    ty: expanded,
                    span,
                };
            }
            if let Some(owner) = Self::nominal_parts(expanded) {
                (tdef, targs) = owner;
            }
        }

        if targs.is_empty()
            && let Some(
                Ty::Struct { def, args } | Ty::Class { def, args } | Ty::Opaque { def, args },
            ) = self.concrete_hint(expected)
            && *def == tdef
            && !args.iter().any(Ty::contains_infer)
        {
            targs.clone_from(args);
        }

        // Built-in opaque runtime handle constructors. `Duration` is an ordinary struct.
        if let Some(wk) = WellKnown::from_def_id(tdef)
            && wk != WellKnown::Duration
        {
            return self.check_builtin_opaque_ctor(wk, &targs, args, span);
        }

        // 1. Check explicit `init` declarations first (`guide/src/structs-and-classes.md`)!
        if let Some(inits) = self.ctx.explicit_inits.get(&tdef).cloned()
            && !inits.is_empty()
        {
            for idef in &inits {
                let sig = self.ctx.funcs[idef].clone();
                if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "initializer `{}` of `{}` is private",
                                sig.callable_key,
                                self.ctx.def_name(tdef)
                            ))
                            .with_code("E0364")
                            .with_primary_label(
                                span,
                                "initializer is private to its defining module",
                            )
                            .with_secondary_label(sig.span, "declared private here"),
                        );
                        return HirExpr::error(span);
                    }
                    // An explicit initializer owns no method generics. Its
                    // arguments belong to the nominal type and the enclosing
                    // impl. Seed those before checking nil and enum literals,
                    // then validate both explicit and inferred arguments.
                    let name = self.ctx.def_name(tdef);
                    let generics = self.ctx.nominal_generics(tdef).to_vec();
                    if !self.check_explicit_type_arg_arity(&name, generics.len(), targs.len(), span)
                    {
                        return HirExpr::error(span);
                    }
                    let (receiver, subst) = self.bind_static_receiver(tdef, &sig, &targs, span);
                    let target = CallTarget::direct(*idef, vec![]);
                    let call = self.check_call_with_sig(
                        sig,
                        None,
                        receiver.as_ref(),
                        target,
                        subst,
                        &[],
                        args,
                        &mapping,
                        CallContext::Direct(None),
                        span,
                    );
                    if let Ty::Class { args, .. } | Ty::Struct { args, .. } = &call.ty {
                        self.check_generic_param_bounds(&name, &generics, args, span);
                    }
                    return call;
                }
            }
            emit_label_mismatch(
                self.ctx,
                &self.ctx.def_name(tdef),
                arg_labels,
                span,
                args,
                &inits,
                self.bag,
            );
            return HirExpr::error(span);
        }

        // 2. Synthesized struct memberwise `init` (`guide/src/structs-and-classes.md`)!
        if let Some(s) = self.ctx.structs.get(&tdef).cloned() {
            let Some(ops) = s.synthesized_ops.clone() else {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{}` has no accessible memberwise initializer",
                        s.name
                    ))
                    .with_code("E0364")
                    .with_primary_label(span, "cannot construct directly"),
                );
                return HirExpr::error(span);
            };
            let is_external = s.module_id != self.module_id;
            if is_external && !ops.vis.is_pub() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "synthesized initializer of `{}` is module-private",
                        s.name
                    ))
                    .with_code("E0364")
                    .with_primary_label(
                        span,
                        "cannot construct directly outside its defining module (private fields lack defaults)",
                    ),
                );
                return HirExpr::error(span);
            }

            // Visible fields for this caller: external callers only see `pub` fields (`guide/src/structs-and-classes.md`)!
            let visible_fields: Vec<&crate::collect::FieldInfo> = if is_external {
                s.fields.iter().filter(|f| f.vis.is_pub()).collect()
            } else {
                s.fields.iter().collect()
            };

            // Check if external caller tried to supply a private field label!
            if is_external {
                for (i, lbl) in arg_labels.iter().enumerate() {
                    if let Some(l) = lbl
                        && s.fields.iter().any(|f| !f.vis.is_pub() && f.name == *l)
                    {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "argument label `{l}:` is private and omitted from `{}`'s public initializer",
                                s.name
                            ))
                            .with_code("E0365")
                            .with_primary_label(args[i].span, "private field label not accepted by importers"),
                        );
                        return HirExpr::error(span);
                    }
                }
            }

            // Match ordered labels against `visible_fields` (allowing omission of defaulted fields).
            let mut matched_fields = Vec::new();
            let mut fi = 0usize;
            for (ai, albl) in arg_labels.iter().enumerate() {
                let mut found = None;
                while fi < visible_fields.len() {
                    let f = visible_fields[fi];
                    if albl.as_deref() == Some(f.name.as_str()) {
                        found = Some(f);
                        fi += 1;
                        break;
                    } else if f.default_expr.is_some() {
                        fi += 1;
                    } else {
                        break;
                    }
                }
                if let Some(f) = found {
                    matched_fields.push((ai, f));
                } else {
                    let expected_lbls: Vec<String> = visible_fields
                        .iter()
                        .map(|f| format!("{}:", f.name))
                        .collect();
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "incorrect arguments for `{}` initializer: expected `{}({})`",
                            s.name,
                            s.name,
                            expected_lbls.join("")
                        ))
                        .with_code("E0236")
                        .with_primary_label(
                            args[ai].span,
                            "unexpected or out-of-order argument label",
                        ),
                    );
                    return HirExpr::error(span);
                }
            }
            // Remaining visible fields must have defaults!
            while fi < visible_fields.len() {
                let f = visible_fields[fi];
                if f.default_expr.is_none() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "missing required argument `{}:` in call to `{}`",
                            f.name, s.name
                        ))
                        .with_code("E0236")
                        .with_primary_label(span, format!("missing `{}:`", f.name)),
                    );
                    return HirExpr::error(span);
                }
                fi += 1;
            }

            let Some((final_targs, hargs)) = self.check_memberwise_arguments(
                &s.name,
                &s.generics,
                &targs,
                matched_fields.iter().map(|(i, f)| (&args[*i], &f.ty)),
                span,
            ) else {
                return HirExpr::error(span);
            };
            return HirExpr::call(
                CallTarget::StructInit {
                    struct_def: tdef,
                    type_args: final_targs.clone(),
                    supplied_fields: matched_fields.iter().map(|(_, f)| f.index).collect(),
                },
                hargs,
                Ty::Struct {
                    def: tdef,
                    args: final_targs,
                },
                span,
            );
        }

        // 3. Synthesized class memberwise `init` (ALWAYS module-private, `guide/src/structs-and-classes.md`)!
        if let Some(c) = self.ctx.classes.get(&tdef).cloned() {
            if c.module_id != self.module_id {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "generated initializer for class `{}` is module-private",
                        c.name
                    ))
                    .with_code("E0364")
                    .with_primary_label(span, "classes do not export generated initializers"),
                );
                return HirExpr::error(span);
            }
            let Some(init_def) = c.synthesized_init else {
                return HirExpr::error(span);
            };
            let sig = self.ctx.funcs[&init_def].clone();
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                let Some((final_targs, hargs)) = self.check_memberwise_arguments(
                    &c.name,
                    &c.generics,
                    &targs,
                    mapping
                        .iter()
                        .enumerate()
                        .map(|(i, &pi)| (&args[i], &sig.params[pi].ty)),
                    span,
                ) else {
                    return HirExpr::error(span);
                };
                return HirExpr::call(
                    CallTarget::ClassInit {
                        class_def: tdef,
                        type_args: final_targs.clone(),
                        supplied_fields: mapping,
                    },
                    hargs,
                    Ty::Class {
                        def: tdef,
                        args: final_targs,
                    },
                    span,
                );
            }
            emit_label_mismatch(
                self.ctx,
                &c.name,
                arg_labels,
                span,
                args,
                &[init_def],
                self.bag,
            );
            return HirExpr::error(span);
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "`{}` cannot be constructed directly",
                self.ctx.def_name(tdef)
            ))
            .with_code("E0364")
            .with_primary_label(span, "not constructible"),
        );
        HirExpr::error(span)
    }

    /// Match labels and visibility separately for structs and classes. Both
    /// generated initializers infer their field types from the same rules.
    fn check_memberwise_arguments<'b>(
        &mut self,
        name: &str,
        generics: &[crate::hir::HirGenericParam],
        type_args: &[Ty],
        fields: impl ExactSizeIterator<Item = (&'b CallArg, &'b Ty)> + Clone,
        span: Span,
    ) -> Option<(Vec<Ty>, Vec<HirExpr>)> {
        if !self.check_explicit_type_arg_arity(name, generics.len(), type_args.len(), span) {
            return None;
        }
        if generics.is_empty() {
            // Ordinary records need neither a substitution nor deferred slots.
            let arguments = fields
                .map(|(arg, field)| {
                    let value = self.check_call_arg(arg, Some(field));
                    self.check_argument_fits(field, &value, arg, "field value");
                    value
                })
                .collect();
            return Some((Vec::new(), arguments));
        }
        // Preserve the known parts of each field. For example [UInt8: T]
        // constrains the key literal even before the value tells us T.
        let mut subst = HashMap::with_capacity(generics.len());
        for (index, param) in generics.iter().enumerate() {
            let ty = type_args
                .get(index)
                .cloned()
                .unwrap_or_else(|| self.fresh_infer());
            subst.insert(param.id, ty);
        }
        let checked = self.infer_arguments(fields.clone(), generics, &mut subst, None);
        let mut types = Vec::with_capacity(generics.len());
        for param in generics {
            let Some(ty) = subst.get(&param.id).filter(|ty| !ty.contains_infer()) else {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot infer type argument `{}` for `{name}`",
                        param.name
                    ))
                    .with_code("E0359")
                    .with_primary_label(span, "supply the type argument or annotate the result"),
                );
                return None;
            };
            types.push(ty.clone());
        }
        self.check_generic_param_bounds(name, generics, &types, span);

        // Earlier empty collections and missing payloads need their final
        // element layouts before the constructor crosses into MIR.
        let mut arguments = Vec::with_capacity(fields.len());
        for ((arg, field), value) in fields.zip(checked) {
            let mut value = value?;
            let expected = field.substitute(&subst, None);
            results::complete_argument(self.ctx, &mut value, &expected);
            self.check_argument_fits(&expected, &value, arg, "field value");
            arguments.push(value);
        }
        Some((types, arguments))
    }

    fn check_numeric_conversion(&mut self, target: Ty, args: &[CallArg], span: Span) -> HirExpr {
        let bad_args = |this: &mut Self| {
            let name = this.ctx.display_ty(&target);
            let example = if target == Ty::Float64 {
                format!("expected `{name}(value)`")
            } else {
                format!(
                    "use `{name}(value)`, `{name}(exactly: value)` or `{name}(truncatingIfNeeded: value)`"
                )
            };
            this.invalid_constructor(
                span,
                format!("`{name}` requires one numeric argument"),
                example,
            )
        };
        let [input] = args else { return bad_args(self) };
        let mode = match input.label.as_ref().map(|s| s.name.as_str()) {
            None => NumericConversion::Checked,
            Some("exactly") if matches!(target, Ty::Int(_)) => NumericConversion::Exact,
            Some("truncatingIfNeeded") if matches!(target, Ty::Int(_)) => {
                NumericConversion::Truncating
            }
            _ => return bad_args(self),
        };
        let integers_only = mode != NumericConversion::Checked;
        let arg = self.check_call_arg(input, None);
        let valid = matches!(arg.ty, Ty::Int(_) | Ty::Error)
            || !integers_only
                && (arg.ty == Ty::Float64 || arg.ty == Ty::Bool && matches!(target, Ty::Int(_)));
        if !valid {
            let actual = self.ctx.display_ty(&arg.ty);
            let expected = if integers_only {
                "an integer"
            } else {
                "a number"
            };
            self.bag.emit(
                Diagnostic::error(format!("invalid conversion from `{actual}`"))
                    .with_code("E0236")
                    .with_primary_label(arg.span, format!("expected {expected}")),
            );
        }
        HirExpr::call(
            CallTarget::NumericConversion(mode),
            vec![arg],
            if mode == NumericConversion::Exact {
                Ty::optional(target)
            } else {
                target
            },
            span,
        )
    }

    fn invalid_constructor(
        &mut self,
        span: Span,
        message: impl Into<String>,
        help: impl Into<String>,
    ) -> HirExpr {
        self.bag.emit(
            Diagnostic::error(message)
                .with_code("E0236")
                .with_primary_label(span, help),
        );
        HirExpr::error(span)
    }

    fn check_builtin_opaque_ctor(
        &mut self,
        wk: WellKnown,
        type_args: &[Ty],
        args: &[CallArg],
        span: Span,
    ) -> HirExpr {
        // Most handles infer their payload from the initial value. A
        // service has no such argument and needs a type or an outer hint.
        if let Some(handle) = self.ctx.opaques.get(&wk.def_id())
            && (!type_args.is_empty() || wk == WellKnown::Service)
            && !crate::collect::check_type_arity(
                &handle.name,
                handle.generics.len(),
                type_args.len(),
                span,
                self.bag,
            )
        {
            return HirExpr::error(span);
        }
        if !crate::collect::check_atomic_argument(wk.def_id(), type_args, span, self.bag) {
            return HirExpr::error(span);
        }

        // Type-check the argument at the boundary. Lowering must never guess an
        // initial value or silently discard extra arguments and their effects.
        let mut inputs = Vec::new();
        let mut constructor = wk;
        let generics = match wk {
            WellKnown::Atomic | WellKnown::Semaphore | WellKnown::Pool => {
                let label = if wk == WellKnown::Pool {
                    Some("limit")
                } else {
                    None
                };
                let [arg] = args else {
                    return self.invalid_int_handle(wk, span);
                };
                if arg.label.as_ref().map(|l| l.name.as_str()) != label {
                    return self.invalid_int_handle(wk, span);
                }
                let value = self.check_call_arg(arg, Some(&Ty::int()));
                self.check_assignable(&Ty::int(), &value.ty, arg.span, "initial value");
                inputs.push(value);
                if wk == WellKnown::Pool {
                    constructor = WellKnown::PoolCtor;
                }
                if wk == WellKnown::Atomic {
                    vec![Ty::int()]
                } else {
                    vec![]
                }
            }
            WellKnown::Mutex => {
                let [CallArg { label: None, .. }] = args else {
                    return self.invalid_constructor(
                        span,
                        "`Mutex` requires one initial value",
                        "expected `Mutex(value)`",
                    );
                };
                let value = self.check_call_arg(&args[0], type_args.first());
                let ty = value.ty.clone();
                if let Some(expected) = type_args.first() {
                    self.check_assignable(expected, &ty, value.span, "Mutex initial value");
                }
                if !ty.is_error()
                    && !satisfies_trait(self.ctx, &ty, WellKnown::Send.def_id(), &self.where_env)
                {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "`Mutex` payload type `{}` must conform to `Send`",
                            self.ctx.display_ty(&ty)
                        ))
                        .with_code("E0370")
                        .with_primary_label(value.span, "not `Send`"),
                    );
                }
                inputs.push(value);
                vec![ty]
            }
            WellKnown::Channel => {
                return self.invalid_constructor(
                    span,
                    "`Channel` is internal to the standard library",
                    "use a stream for a sequence of values or a service for requests",
                );
            }
            WellKnown::Service | WellKnown::Cancellation | WellKnown::Hasher => {
                if !args.is_empty() {
                    return self.invalid_constructor(
                        span,
                        format!("`{wk:?}()` takes no arguments"),
                        "expected 0 arguments",
                    );
                }
                if wk == WellKnown::Service {
                    vec![type_args.first().cloned().unwrap_or(Ty::Error)]
                } else {
                    vec![]
                }
            }
            _ => {
                return self.invalid_constructor(
                    span,
                    "this type cannot be constructed directly",
                    "use a factory function",
                );
            }
        };
        let ty = Ty::well_known_opaque(wk, generics.clone());
        HirExpr::call(
            CallTarget::direct(constructor.def_id(), generics),
            inputs,
            ty,
            span,
        )
    }

    fn invalid_int_handle(&mut self, wk: WellKnown, span: Span) -> HirExpr {
        match wk {
            WellKnown::Pool => self.invalid_constructor(
                span,
                "`tasks.Pool` requires a single `limit: Int` argument",
                "expected `tasks.Pool(limit: 64)`",
            ),
            WellKnown::Atomic => self.invalid_constructor(
                span,
                "`Atomic` requires 1 initial `Int` argument",
                "expected `Atomic(0)`",
            ),
            _ => self.invalid_constructor(
                span,
                "`Semaphore` requires one permit count",
                "expected `Semaphore(permits)`",
            ),
        }
    }

    fn check_set_ctor(
        &mut self,
        type_args: &[Ty],
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        if !args.is_empty() {
            self.bag.emit(
                Diagnostic::error(
                    "`Set()` takes no arguments; use `Set.from([...])` to build from an array",
                )
                .with_code("E0236")
                .with_primary_label(span, "expected 0 arguments"),
            );
        }
        let elem_ty = type_args
            .first()
            .cloned()
            .or_else(|| match self.concrete_hint(expected) {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            })
            .unwrap_or_else(|| {
                self.bag.emit(
                    Diagnostic::error("cannot infer element type of empty `Set()`")
                        .with_code("E0367")
                        .with_primary_label(
                            span,
                            "add a type annotation such as `Set<Int>` or write `Set<Int>()`",
                        ),
                );
                Ty::Error
            });
        HirExpr::call(
            CallTarget::direct(WellKnown::SetCtor.def_id(), vec![elem_ty.clone()]),
            vec![],
            Ty::set(elem_ty),
            span,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn check_optional_chain_call(
        &mut self,
        receiver: &Expr,
        method: &ast::Ident,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let hrec = self.check_expr(receiver, None);
        let Some(inner_ty) = self.optional_receiver(&hrec, &method.name, span) else {
            return HirExpr::error(span);
        };
        // Resolve the method in the present branch. The resulting call
        // can use the bound value as self, as the first argument to a free
        // function, or as the owner of a function-valued property.
        self.conditional_member(hrec, inner_ty, span, |this, inner| {
            this.check_instance_method_call(
                inner,
                method,
                type_args,
                args,
                arg_labels,
                CallContext::Chained(expected),
                span,
            )
        })
    }

    /// `receiver?.method(arg)` has the same evaluation, moves and
    /// cancellation behavior as an `if let` with an ordinary call in its
    /// success arm. A hidden local keeps the receiver single-evaluation.
    fn conditional_member(
        &mut self,
        receiver: HirExpr,
        inner: Ty,
        span: Span,
        check: impl FnOnce(&mut Self, HirExpr) -> HirExpr,
    ) -> HirExpr {
        let local = self.add_local("_receiver", inner.clone(), Span::DUMMY);
        self.locals[local.index()].is_temporary = true;
        let member = check(
            self,
            HirExpr {
                kind: HirExprKind::Local(local),
                ty: inner,
                span: Span::DUMMY,
            },
        );
        if member.ty.is_error() {
            return HirExpr::error(span);
        }
        // Lift only a non-optional result. Make this decision here, before
        // a generic T can specialize to an optional at an unrelated call.
        let present = if matches!(member.ty, Ty::Optional(_)) {
            member
        } else {
            HirExpr {
                ty: Ty::optional(member.ty.clone()),
                kind: HirExprKind::some(member),
                span,
            }
        };
        let ty = present.ty.clone();
        HirExpr {
            kind: HirExprKind::If {
                conditions: vec![HirCondition::Let {
                    local,
                    value: receiver,
                }],
                then_branch: HirBlock {
                    stmts: vec![],
                    tail_expr: Some(Box::new(present)),
                    ty: ty.clone(),
                    span,
                },
                else_branch: Some(Box::new(HirExpr {
                    kind: HirExprKind::NilLit,
                    ty: ty.clone(),
                    span: Span::DUMMY,
                })),
            },
            ty,
            span,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_instance_method_call(
        &mut self,
        hrec: HirExpr,
        method: &ast::Ident,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        expected: CallContext<'_>,
        span: Span,
    ) -> HirExpr {
        let rec_ty = self.where_env.normalize(self.ctx, &hrec.ty);
        if rec_ty.is_error() {
            return HirExpr::error(span);
        }

        // 0. Forbid direct / generic / existential calls to `Drop.drop()` (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`, `guide/src/traits-and-generics.md`)!
        if method.name == "drop"
            && arg_labels.is_empty()
            && satisfies_trait(self.ctx, &rec_ty, WellKnown::Drop.def_id(), &self.where_env)
        {
            self.bag.emit(
                Diagnostic::error(
                    "`Drop.drop()` can only be invoked by the runtime on final release",
                )
                .with_code("E0276")
                .with_primary_label(span, "direct calls to `drop()` are forbidden"),
            );
            return HirExpr::error(span);
        }

        // 1. Special handling for synthesized struct `copy(...)` (`guide/src/structs-and-classes.md#memberwise-construction-and-synthesized-copy`)!
        if method.name == "copy" {
            if let Ty::Class { def, .. } = &rec_ty
                && !self
                    .ctx
                    .inherent_methods
                    .get(def)
                    .is_some_and(|ms| ms.iter().any(|m| self.ctx.funcs[m].name == "copy"))
            {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "class `{}` does not have a synthesized `copy` method",
                        self.ctx.def_name(*def)
                    ))
                    .with_code("E0366")
                    .with_primary_label(span, "only structs receive synthesized `copy`"),
                );
                return HirExpr::error(span);
            }
            if let Ty::Struct { def, args: st_args } = &rec_ty {
                // Only use synthesized copy if no inherent `copy` method matches!
                let has_inherent_copy = self
                    .ctx
                    .inherent_methods
                    .get(def)
                    .is_some_and(|ms| ms.iter().any(|m| self.ctx.funcs[m].name == "copy"));
                if !has_inherent_copy {
                    return self.check_struct_copy_call(
                        hrec,
                        *def,
                        st_args.clone(),
                        args,
                        arg_labels,
                        span,
                    );
                }
            }
        }

        let mut wrong_labels = Vec::new();
        // 2. Built-in methods on `Array`, `Result`, `Optional`, `String`, `Dict`, `Set`, `Int`, `Float64`
        let builtin_bucket: Option<&'static str> = match &rec_ty {
            Ty::Array(_) => Some("Array"),
            Ty::Result { .. } => Some("Result"),
            Ty::Optional(_) => Some("Optional"),
            Ty::String => Some("String"),
            Ty::Dict(_, _) => Some("Dict"),
            Ty::Set(_) => Some("Set"),
            Ty::Int(_) => Some("Int"),
            Ty::Float64 => Some("Float64"),
            _ => None,
        };
        if let Some(bucket) = builtin_bucket
            && let Some(methods) = self.ctx.builtin_methods.get(bucket).cloned()
        {
            let matching_base: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| self.ctx.funcs[&m].name == method.name)
                .collect();
            for &mdef in &matching_base {
                let sig = self.ctx.funcs[&mdef].clone();
                if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                    return self.check_builtin_method_call(
                        hrec, &rec_ty, mdef, type_args, args, &mapping, expected, span,
                    );
                }
            }
            if !(method.name == "cursor" && arg_labels.is_empty()) {
                wrong_labels = matching_base;
            }
        }

        // 3. Inherent methods on nominal types (`Struct`, `Class`, `Enum`, `Opaque`)
        if let Some(nom) = rec_ty.nominal_def()
            && let Some(methods) = self.ctx.inherent_methods.get(&nom)
        {
            let matching_base: Vec<DefId> = methods
                .iter()
                .copied()
                .filter(|&m| {
                    !self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == method.name
                })
                .collect();
            for &mdef in &matching_base {
                let sig = &self.ctx.funcs[&mdef];
                if let Some(mapping) = match_call_arguments(sig, arg_labels, args) {
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "method `{}` on `{}` is private",
                                sig.callable_key,
                                self.ctx.def_name(nom)
                            ))
                            .with_code("E0234")
                            .with_primary_label(span, "private method"),
                        );
                        return HirExpr::error(span);
                    }
                    if matches!(
                        WellKnown::from_def_id(mdef),
                        Some(
                            WellKnown::StreamTryMapMethod
                                | WellKnown::StreamTryParMapMethod
                                | WellKnown::StreamTryParMapOrderedMethod
                        )
                    ) {
                        let is_result_stream = matches!(
                            &rec_ty,
                            Ty::Opaque { def, args }
                                if *def == WellKnown::Stream.def_id()
                                    && matches!(args.first(), Some(Ty::Result { .. }))
                        );
                        if !is_result_stream {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "method `{}` requires a receiver of type `Stream<Result<T, E>>`, found `{}`",
                                    method.name,
                                    self.ctx.display_ty(&rec_ty)
                                ))
                                .with_code("E0371")
                                .with_primary_label(span, "expected `Stream<Result<T, E>>` receiver"),
                            );
                            return HirExpr::error(span);
                        }
                    }
                    return self.check_resolved_fn_call(
                        mdef,
                        Some(hrec),
                        type_args,
                        args,
                        &mapping,
                        expected,
                        span,
                    );
                }
            }
            wrong_labels.extend(matching_base);
        }

        // A trait can use the same name with different labels from an inherent
        // method. Try it before reporting an argument mismatch.
        match self.select_trait_method(&rec_ty, &method.name, arg_labels, args, false, span) {
            Ok(Some(hit)) => {
                let is_existential = matches!(rec_ty, Ty::Existential { .. });
                if is_existential
                    && let Some(sig) = self.ctx.funcs.get(&hit.method)
                    && !check_existential_object_safety(
                        sig,
                        &self.ctx.def_name(hit.trait_def),
                        span,
                        self.bag,
                    )
                {
                    return HirExpr::error(span);
                }
                return self.check_trait_method_call(
                    Some(hrec),
                    &rec_ty,
                    hit.conformance,
                    hit.trait_def,
                    hit.method,
                    type_args,
                    args,
                    &hit.mapping,
                    expected,
                    is_existential,
                    span,
                );
            }
            Err(()) => {
                return HirExpr::error(span);
            }
            Ok(None) if !wrong_labels.is_empty() => {
                self.report_other_forms(
                    &rec_ty,
                    wrong_labels,
                    false,
                    method,
                    arg_labels,
                    args,
                    span,
                );
                return HirExpr::error(span);
            }
            Ok(None) => {}
        }

        if let Some(def_id) = crate::ranges::extension(
            self.ctx,
            &self.where_env,
            self.module_id,
            &rec_ty,
            &method.name,
            expected.payload(),
        ) && let Some(mut sig) = self.ctx.funcs.get(&def_id).cloned()
            && !sig.params.is_empty()
        {
            // `ranges` enables extension syntax even for stream adapters
            // whose underlying free function lives in `iter`.
            self.ctx
                .note_import(self.module_id, ModuleId::STD_RANGES, method.span);
            // The checked receiver is the free function's first argument. Keep
            // it once, in source evaluation order, even if it creates a cursor.
            let source = sig.params.remove(0);
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                let mut subst = HashMap::new();
                self.unify_into_subst(&source.ty, &rec_ty, &mut subst);
                self.check_assignable(
                    &source.ty.substitute(&subst, None),
                    &rec_ty,
                    hrec.span,
                    "range source",
                );
                let mut call = self.check_call_with_sig(
                    sig,
                    None,
                    None,
                    CallTarget::direct(def_id, vec![]),
                    subst,
                    type_args,
                    args,
                    &mapping,
                    expected,
                    span,
                );
                if let HirExprKind::Call { args, .. } = &mut call.kind {
                    args.insert(0, hrec);
                }
                return call;
            }
        }

        if method.name == "reversed"
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Iterable.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(Diagnostic::error(format!(
                "`{}` cannot start at the end", self.ctx.display_ty(&rec_ty)))
                .with_code("E0236")
                .with_primary_label(span, "reversal needs an indexable source or a reversible view")
                .with_help("collect the items explicitly with `source.view().toArray().reversed()` or `stream.toArray().reversed()`"));
            return HirExpr::error(span);
        }

        if matches!(method.name.as_str(), "iter" | "view")
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Iterable.def_id(),
                &self.where_env,
            )
            && !satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Sequence.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{}` needs a traversal scope and has no `{}()` method",
                    self.ctx.display_ty(&rec_ty),
                    method.name
                ))
                .with_code("E0236")
                .with_primary_label(span, "an Iterable may start producer tasks")
                .with_help(
                    "use a `for` loop, `source.withCursor { it in ... }` or require a `Sequence`",
                ),
            );
            return HirExpr::error(span);
        }

        // 5. Special helpful diagnostic for `source.cursor()` when `source: Iterable` declares `cursor(in:)` (`guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`)!
        if method.name == "cursor"
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &rec_ty,
                WellKnown::Iterable.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "missing required argument `in:` in call to `cursor(in:)` on `{}`",
                    self.ctx.display_ty(&rec_ty)
                ))
                .with_code("E0236")
                .with_primary_label(span, "only `for` supplies a traversal `Scope` implicitly")
                .with_help(
                    if satisfies_trait(
                        self.ctx,
                        &rec_ty,
                        WellKnown::Sequence.def_id(),
                        &self.where_env,
                    ) {
                        "use `source.iter()` to open a cursor without a scope"
                    } else {
                        "pass the scope explicitly: `source.cursor(in: scope)`"
                    },
                ),
            );
            return HirExpr::error(span);
        }

        // 6. Check unselected Rust FFI method hints (`guide/src/json-and-rust-interop.md#importing-rust-crates-via-finchtoml`)!
        if let Some(nom) = rec_ty.nominal_def()
            && let Some(owner_mod) = self.ctx.def_module(nom)
            && let Some(scope) = self.ctx.modules.get(&owner_mod)
        {
            let owner_name = self.ctx.def_name(nom);
            if let Some(hint) = scope.unselected_hints.iter().find(|h| {
                h.owner_type.as_deref() == Some(owner_name.as_str()) && h.finch_name == method.name
            }) {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "method `{owner_name}.{}` is not exported by Rust dependency `{}`",
                        method.name, scope.name
                    ))
                    .with_code("E0235")
                    .with_primary_label(span, "not in `[rust.<pkg>].exports`")
                    .with_help(hint.suggestion.clone()),
                );
                return HirExpr::error(span);
            }
        }

        // 7. Built-in trait methods on primitive / container types (`Debug`, `Display`, `Encode`, `Equatable`, `Hashable`, `Comparable`, `Iterable`)
        let builtin_trait_method: Option<(WellKnown, WellKnown)> = match method.name.as_str() {
            "debugDescription" => Some((WellKnown::Debug, WellKnown::DebugDescriptionMethod)),
            "description" => Some((WellKnown::Display, WellKnown::DisplayDescriptionMethod)),
            "encode" => Some((WellKnown::Encode, WellKnown::EncodeMethod)),
            "equals" => Some((WellKnown::Equatable, WellKnown::EquatableEqualsMethod)),
            "hash" => Some((WellKnown::Hashable, WellKnown::HashableHashMethod)),
            "compare" => Some((WellKnown::Comparable, WellKnown::ComparableCompareMethod)),
            "cursor" => Some((WellKnown::Iterable, WellKnown::IterableCursorMethod)),
            "iter" => Some((WellKnown::Sequence, WellKnown::SequenceIterMethod)),
            "withCursor" => Some((WellKnown::Iterable, WellKnown::IterableWithCursorMethod)),
            "next" => Some((WellKnown::Cursor, WellKnown::CursorNextMethod)),
            _ => None,
        };
        if let Some((trait_wk, method_wk)) = builtin_trait_method
            && satisfies_trait(self.ctx, &rec_ty, trait_wk.def_id(), &self.where_env)
        {
            let sig = self.ctx.funcs[&method_wk.def_id()].clone();
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                return self.check_trait_method_call(
                    Some(hrec),
                    &rec_ty,
                    None,
                    trait_wk.def_id(),
                    method_wk.def_id(),
                    type_args,
                    args,
                    &mapping,
                    expected,
                    false,
                    span,
                );
            }
        }

        // A function-valued member is still a property read. In particular
        // visibility, actor isolation and generic substitution all apply.
        if let Some(property) = self.declared_property(&hrec, &rec_ty, method) {
            let field = property.read(hrec, method, method.span);
            return self.check_indirect_call(field, type_args.len(), args, arg_labels, span);
        }

        // 9. Check if `receiver` is `any Trait` calling a non-object-safe method (like `any Cursor.next()` or `any Decode.decode`)!
        if let Ty::Existential { traits, .. } = &rec_ty {
            for &tdef in traits {
                if let Some(tinfo) = self.ctx.traits.get(&tdef).cloned() {
                    for mdef in tinfo.methods {
                        let sig = self.ctx.funcs[&mdef].clone();
                        if sig.name == method.name {
                            let tname = self.ctx.def_name(tdef);
                            check_existential_object_safety(&sig, &tname, span, self.bag);
                            return HirExpr::error(span);
                        }
                    }
                }
            }
        }

        if matches!(
            method.name.as_str(),
            "iter" | "cursor" | "withCursor" | "view" | "reversed"
        ) && crate::ranges::report_walk(
            self.ctx,
            &rec_ty,
            WellKnown::Iterable.def_id(),
            hrec.span,
            self.bag,
        ) {
            return HirExpr::error(span);
        }

        // A trait can have the method with other labels.
        if self.report_other_forms(&rec_ty, vec![], false, method, arg_labels, args, span) {
            return HirExpr::error(span);
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no method `{}`",
                self.ctx.display_ty(&rec_ty),
                CallableKey::new(&method.name, arg_labels.to_vec())
            ))
            .with_code("E0358")
            .with_primary_label(method.span, "method not found")
            .with_hint(hints::method(&rec_ty, &method.name)),
        );
        HirExpr::error(span)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_struct_copy_call(
        &mut self,
        hrec: HirExpr,
        sdef: DefId,
        st_args: Vec<Ty>,
        args: &[CallArg],
        arg_labels: &[Option<String>],
        span: Span,
    ) -> HirExpr {
        let s = self.ctx.structs[&sdef].clone();
        let Some(ops) = s.synthesized_ops.clone() else {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{}` has no synthesized `copy` because it defines an explicit `init`",
                    s.name
                ))
                .with_code("E0366")
                .with_primary_label(
                    span,
                    "synthesized `copy` suppressed by explicit initializer",
                ),
            );
            return HirExpr::error(span);
        };
        let is_external = s.module_id != self.module_id;
        if is_external && !ops.vis.is_pub() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "synthesized `copy` on `{}` is module-private",
                    s.name
                ))
                .with_code("E0366")
                .with_primary_label(span, "cannot call `copy` outside defining module"),
            );
            return HirExpr::error(span);
        }

        let subst = bind_generics(&s.generics, &st_args);

        let mut supplied_fields = Vec::with_capacity(args.len());
        let mut hargs = Vec::with_capacity(args.len());
        let mut last_idx: Option<usize> = None;

        for (i, (arg, lbl)) in args.iter().zip(arg_labels.iter()).enumerate() {
            let Some(lname) = lbl else {
                self.bag.emit(
                    Diagnostic::error("`copy` requires labeled field arguments")
                        .with_code("E0236")
                        .with_primary_label(args[i].span, "missing field label"),
                );
                return HirExpr::error(span);
            };
            let Some(finfo) = s.fields.iter().find(|f| f.name == *lname) else {
                self.bag.emit(
                    Diagnostic::error(format!("struct `{}` has no stored field `{lname}`", s.name))
                        .with_code("E0341")
                        .with_primary_label(args[i].span, "unknown field label in `copy`"),
                );
                return HirExpr::error(span);
            };
            if is_external && !finfo.vis.is_pub() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "field label `{lname}:` is private and omitted from `{}`'s public `copy`",
                        s.name
                    ))
                    .with_code("E0365")
                    .with_primary_label(
                        args[i].span,
                        "private field cannot be supplied by importers",
                    ),
                );
                return HirExpr::error(span);
            }
            if let Some(prev) = last_idx {
                if finfo.index == prev {
                    self.bag.emit(
                        Diagnostic::error(format!("duplicate field label `{lname}:` in `copy`"))
                            .with_code("E0236")
                            .with_primary_label(args[i].span, "repeated field label"),
                    );
                    return HirExpr::error(span);
                }
                if finfo.index < prev {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "field label `{lname}:` in `copy` is out of declaration order"
                        ))
                        .with_code("E0236")
                        .with_primary_label(
                            args[i].span,
                            "fields in `copy` must appear in declaration order",
                        ),
                    );
                    return HirExpr::error(span);
                }
            }
            last_idx = Some(finfo.index);
            supplied_fields.push(finfo.index);
            let fty = finfo.ty.substitute(&subst, None);
            let ha = self.check_call_arg(arg, Some(&fty));
            self.check_argument_fits(&fty, &ha, arg, "copy field argument");
            hargs.push(ha);
        }

        HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: Some(Box::new(hrec)),
                target: CallTarget::StructCopy {
                    struct_def: sdef,
                    supplied_fields,
                },
                args: hargs,
            },
            ty: Ty::Struct {
                def: sdef,
                args: st_args,
            },
            span,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_builtin_method_call(
        &mut self,
        hrec: HirExpr,
        rec_ty: &Ty,
        mdef: DefId,
        type_args: &[Ty],
        args: &[CallArg],
        param_mapping: &[usize],
        expected: CallContext<'_>,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&mdef].clone();
        if matches!(rec_ty, Ty::Int(kind) if !kind.is_signed())
            && matches!(
                WellKnown::from_def_id(mdef),
                Some(WellKnown::IntSatNegMethod | WellKnown::IntSatAbsMethod)
            )
        {
            self.bag.emit(
                Diagnostic::error(format!("`{}` requires a signed integer receiver", sig.name))
                    .with_code("E0354")
                    .with_primary_label(hrec.span, "this integer is unsigned"),
            );
            return HirExpr::error(span);
        }
        let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();

        if let Ty::Array(elem) = rec_ty
            && mdef == WellKnown::ArraySortedMethod.def_id()
            && !satisfies_trait(
                self.ctx,
                elem,
                WellKnown::Comparable.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "sorted() requires elements conforming to `Comparable`, found `{}`",
                    self.ctx.display_ty(elem)
                ))
                .with_code("E0371")
                .with_primary_label(hrec.span, "these elements have no default order")
                .with_help("implement Comparable or pass a predicate to `sorted(by:)`"),
            );
        }
        if let Ty::Array(elem) = rec_ty
            && matches!(
                WellKnown::from_def_id(mdef),
                Some(
                    WellKnown::ArrayContainsMethod
                        | WellKnown::ArrayFirstIndexOfMethod
                        | WellKnown::ArrayFirstIndexOfInMethod
                        | WellKnown::ArrayLastIndexOfMethod
                        | WellKnown::ArrayLastIndexOfInMethod
                        | WellKnown::ArrayHasPrefixMethod
                        | WellKnown::ArrayHasSuffixMethod
                        | WellKnown::ArraySplitOnceMethod
                        | WellKnown::ArraySplitLastMethod
                )
            )
            && !satisfies_trait(
                self.ctx,
                elem,
                WellKnown::Equatable.def_id(),
                &self.where_env,
            )
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "`{}` requires elements conforming to `Equatable`, found `{}`",
                    sig.callable_key, self.ctx.display_ty(elem)
                ))
                .with_code("E0371")
                .with_primary_label(hrec.span, "these elements cannot be compared for equality")
                .with_help("supply an Equatable conformance or use a predicate search such as `firstIndex(where:)`"),
            );
        }
        // Bind receiver container type parameters
        match rec_ty {
            Ty::Array(elem) | Ty::Set(elem) => {
                subst.insert(TypeParamId::new(0), (**elem).clone());
            }
            Ty::Dict(k, v) => {
                subst.insert(TypeParamId::new(0), (**k).clone());
                subst.insert(TypeParamId::new(u32::MAX - 1), (**v).clone());
            }
            Ty::Result { ok, err } => {
                let res_info = &self.ctx.enums[&WellKnown::Result.def_id()];
                subst.insert(res_info.generics[0].id, (**ok).clone());
                subst.insert(res_info.generics[1].id, (**err).clone());
            }
            Ty::Optional(inner) => {
                let opt_info = &self.ctx.enums[&WellKnown::Optional.def_id()];
                subst.insert(opt_info.generics[0].id, (**inner).clone());
            }
            _ => {}
        }

        self.check_call_with_sig(
            sig,
            Some(hrec),
            Some(rec_ty),
            CallTarget::direct(mdef, vec![]),
            subst,
            type_args,
            args,
            param_mapping,
            expected,
            span,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn check_resolved_fn_call(
        &mut self,
        fdef: DefId,
        hrec: Option<HirExpr>,
        type_args: &[Ty],
        args: &[CallArg],
        param_mapping: &[usize],
        expected: CallContext<'_>,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&fdef].clone();
        // An inherent extension may come from an import even when the
        // receiver itself is always available (for example Socket.use).
        let receiver_module = hrec
            .as_ref()
            .and_then(|r| r.ty.nominal_def())
            .and_then(|def| self.ctx.def_module(def));
        if sig.module_id != self.module_id && receiver_module != Some(sig.module_id) {
            self.ctx.note_import(self.module_id, sig.module_id, span);
        }
        let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();
        let rec_ty = hrec
            .as_ref()
            .map(|r| self.where_env.normalize(self.ctx, &r.ty));

        // Seed owner type generic params from receiver!
        if let Some(rty) = &rec_ty {
            if let Ty::Struct { def, args }
            | Ty::Class { def, args }
            | Ty::Enum { def, args }
            | Ty::Opaque { def, args } = rty
            {
                subst.extend(bind_generics(self.ctx.nominal_generics(*def), args));
            }
            if let Some(ot) = &sig.owner_ty {
                self.unify_into_subst(ot, rty, &mut subst);
            }
        }

        let target = if sig.is_external_ffi {
            CallTarget::ExternalFfi {
                module_id: sig.module_id,
                c_symbol: sig.ffi_c_symbol.clone().unwrap_or_default(),
                is_blocking: sig.ffi_is_blocking,
            }
        } else {
            CallTarget::direct(fdef, vec![])
        };

        self.check_call_with_sig(
            sig,
            hrec,
            rec_ty.as_ref(),
            target,
            subst,
            type_args,
            args,
            param_mapping,
            expected,
            span,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn check_trait_method_call(
        &mut self,
        hrec: Option<HirExpr>,
        rec_ty: &Ty,
        conf_id: Option<crate::ids::ConformanceId>,
        trait_def: DefId,
        mdef: DefId,
        type_args: &[Ty],
        args: &[CallArg],
        param_mapping: &[usize],
        expected: CallContext<'_>,
        is_existential: bool,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&mdef].clone();
        // A trait implementation can introduce its own type parameter IDs.
        // Bind them from the concrete receiver before checking the method's
        // result (e.g. PullSource<String>.next() must return String?).
        let mut subst = HashMap::new();
        if let Some(owner) = &sig.owner_ty {
            self.unify_into_subst(owner, rec_ty, &mut subst);
        }
        let conf_id = conf_id.filter(|_| mdef != WellKnown::IterableWithCursorMethod.def_id());
        let static_receiver = hrec.is_none().then(|| Box::new(rec_ty.clone()));
        let target = if is_existential {
            CallTarget::ExistentialWitness {
                trait_def,
                method_def: mdef,
            }
        } else if let Some(cid) = conf_id {
            CallTarget::TraitConformance {
                conformance: cid,
                trait_def,
                method_def: mdef,
                static_receiver,
                type_args: vec![],
            }
        } else {
            CallTarget::GenericTrait {
                trait_def,
                method_def: mdef,
                static_receiver,
                type_args: vec![],
            }
        };
        self.check_call_with_sig(
            sig,
            hrec,
            Some(rec_ty),
            target,
            subst,
            type_args,
            args,
            param_mapping,
            expected,
            span,
        )
    }

    /// Both regular calls and generated initializers can learn a closure's
    /// input type from a later argument. Check each expression once. Slots
    /// stay in source order so evaluation and ownership transfer do too.
    fn infer_arguments<'b>(
        &mut self,
        arguments: impl ExactSizeIterator<Item = (&'b CallArg, &'b Ty)> + Clone,
        generics: &[crate::hir::HirGenericParam],
        subst: &mut HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
    ) -> Vec<Option<HirExpr>> {
        let mut checked = Vec::with_capacity(arguments.len());
        for (arg, pattern) in arguments.clone() {
            if matches!(arg.value.kind, ExprKind::Closure { .. }) {
                checked.push(None);
                continue;
            }
            let expected = pattern.substitute(subst, self_ty);
            let hint = (self.has_hint(&expected) && !mentions_unbound_param(&expected, generics))
                .then_some(&expected);
            let value = self.check_call_arg(arg, hint);
            self.unify_into_subst(pattern, &value.ty, subst);
            checked.push(Some(value));
        }

        for ((arg, pattern), slot) in arguments.zip(&mut checked) {
            if slot.is_some() {
                continue;
            }
            let mut closure_subst = subst.clone();
            for gp in generics {
                closure_subst
                    .entry(gp.id)
                    .or_insert_with(|| self.fresh_infer());
            }
            let expected = self
                .where_env
                .normalize(self.ctx, &pattern.substitute(&closure_subst, self_ty));
            let value = self.check_call_arg(arg, Some(&expected));
            self.unify_into_subst(pattern, &value.ty, subst);
            *slot = Some(value);
        }
        checked
    }

    #[allow(clippy::too_many_arguments)]
    fn check_call_with_sig(
        &mut self,
        sig: FuncSig,
        hrec: Option<HirExpr>,
        self_ty: Option<&Ty>,
        mut target: CallTarget,
        mut subst: HashMap<TypeParamId, Ty>,
        explicit_type_args: &[Ty],
        args: &[CallArg],
        param_mapping: &[usize],
        expected: CallContext<'_>,
        span: Span,
    ) -> HirExpr {
        crate::process_text::check_interpolation(&sig, args, param_mapping, self.bag);

        // 1. Seed explicit generic arguments.
        if !self.check_explicit_type_arg_arity(
            &sig.name,
            sig.generics.len(),
            explicit_type_args.len(),
            span,
        ) {
            return HirExpr::error(span);
        }
        for (gp, a) in sig.generics.iter().zip(explicit_type_args.iter()) {
            subst.insert(gp.id, a.clone());
        }

        let optional_result = self.seed_call_result(expected, &sig.ret_ty, &mut subst);

        let inputs = args.iter().zip(param_mapping).map(|(arg, &pi)| {
            let param = &sig.params[pi];
            let pattern = match &param.ty {
                Ty::Array(element) if param.is_variadic => element.as_ref(),
                other => other,
            };
            (arg, pattern)
        });
        let mut checked_args = self.infer_arguments(inputs, &sig.generics, &mut subst, self_ty);
        self.finish_call_result(optional_result, &mut subst);

        // Validate all arguments against the final substituted parameter types.
        let mut hargs = Vec::with_capacity(args.len());
        for (ai, &pi) in param_mapping.iter().enumerate() {
            let mut ha = checked_args[ai]
                .take()
                .unwrap_or_else(|| HirExpr::error(args.get(ai).map_or(span, |a| a.span)));
            let raw_pty = &sig.params[pi].ty;
            // Inference has seen all arguments. A failed argument (possibly
            // diagnosed at a local's initializer) can only explain gaps in
            // its own parameter. Preserve evidence from other arguments and
            // still report an ambiguous result type in `build<T, E>(_: [T])`.
            if !sig.generics.is_empty()
                && ha.ty.contains_error()
                && (matches!(ha.kind, HirExprKind::Local(_) | HirExprKind::Error)
                    || matches!(ha.kind, HirExprKind::ModuleLet(id)
                    if self.ctx.module_lets.get(&id).is_some_and(|ml| ml.failed_dependency()))
                    || self.bag.diagnostics().iter().any(|d| {
                        d.is_error() && d.primary_span().is_some_and(|s| ha.span.contains_span(s))
                    }))
            {
                for gp in &sig.generics {
                    if subst.get(&gp.id).is_none_or(Ty::contains_infer)
                        && mentions_unbound_param(raw_pty, std::slice::from_ref(gp))
                    {
                        subst.insert(gp.id, Ty::Error);
                    }
                }
            }
            let final_pty = self
                .where_env
                .normalize(self.ctx, &raw_pty.substitute(&subst, self_ty));
            let expected_elem = if sig.params[pi].is_variadic {
                match final_pty {
                    Ty::Array(inner) => *inner,
                    other => other,
                }
            } else {
                final_pty
            };
            if !expected_elem.contains_infer() {
                // Inference may have read this argument without its context.
                ha = self.convert_function(ha, Some(&expected_elem));
                results::complete_argument(self.ctx, &mut ha, &expected_elem);
                if sig.module_id == ModuleId::STD_TERM
                    && sig.name == "append"
                    && pi == 0
                    && expected_elem == Ty::String
                    && let Some(scope) = self.ctx.modules.get(&ModuleId::STD_TERM)
                    && scope.types.get("LineBuilder").copied() == sig.owner_def
                    && let Some(actual) = ha.ty.nominal_def()
                    && let Some(label) = [("Span", "span"), ("Line", "line")].into_iter().find_map(
                        |(name, label)| (scope.types.get(name) == Some(&actual)).then_some(label),
                    )
                {
                    let value = match &args[ai].value.kind {
                        ExprKind::Ident(ident) => ident.name.as_str(),
                        _ => label,
                    };
                    self.bag.emit(
                        Diagnostic::error("unlabeled `append` takes a `String`")
                            .with_code("E0371")
                            .with_primary_label(args[ai].span, format!("missing `{label}:` label"))
                            .with_help(format!(
                                "use `append({label}: {value})` to preserve the style"
                            )),
                    );
                } else if sig.module_id == ModuleId::STD_STRINGS
                    && matches!(sig.name.as_str(), "decodeUtf16" | "decodeUtf32")
                    && ha.ty == Ty::array(Ty::u8())
                {
                    let code = if sig.name == "decodeUtf16" {
                        "utf16"
                    } else {
                        "utf32"
                    };
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "expected `{}` code units, found `[UInt8]` bytes",
                            self.ctx.display_ty(&expected_elem)
                        ))
                        .with_code("E0371")
                        .with_primary_label(args[ai].span, "raw bytes need an explicit byte order")
                        .with_help(format!(
                            "use `strings.decode(bytes, as: .{code}(.little))` or choose `.big`"
                        )),
                    );
                // A positional variadic takes elements. When a labeled list
                // form exists, show the exact alternative.
                } else if sig.params[pi].is_variadic
                    && sig.params.len() == 1
                    && args.len() == 1
                    && let Ty::Array(inner) = &ha.ty
                    && self.where_env.are_equal(self.ctx, inner, &expected_elem)
                    && let Some(scope) = self.ctx.modules.get(&sig.module_id)
                    && let Some(candidates) = scope.funcs_by_base.get(&sig.name)
                    && let Some(label) = candidates.iter().find_map(|id| {
                        let other = self.ctx.funcs.get(id)?;
                        let [param] = other.params.as_slice() else {
                            return None;
                        };
                        if !param.is_variadic
                            && (other.module_id == self.module_id
                                || other.vis == crate::hir::Vis::Pub)
                            && self.where_env.are_equal(self.ctx, &param.ty, &ha.ty)
                        {
                            param.ext_label.as_deref()
                        } else {
                            None
                        }
                    })
                {
                    let prefix = if self.module_id == sig.module_id {
                        String::new()
                    } else {
                        format!("{}.", scope.name)
                    };
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "type mismatch in argument: expected `{}`, found `{}`",
                            self.ctx.display_ty(&expected_elem),
                            self.ctx.display_ty(&ha.ty),
                        ))
                        .with_code("E0371")
                        .with_primary_label(
                            args[ai].span,
                            "each variadic argument must be a single element",
                        )
                        .with_help(format!(
                            "pass the array with `{prefix}{}({label}: ...)`",
                            sig.name
                        )),
                    );
                } else if !mentions_unbound_param(&expected_elem, &sig.generics) {
                    self.check_argument_fits(&expected_elem, &ha, &args[ai], "argument");
                } else if matches!(expected_elem, Ty::Fn { .. })
                    && !matches!(ha.ty, Ty::Fn { .. } | Ty::Error | Ty::Never)
                {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "type mismatch in argument: expected `{}`, found `{}`",
                            self.ctx.display_ty(&expected_elem),
                            self.ctx.display_ty(&ha.ty)
                        ))
                        .with_code("E0371")
                        .with_primary_label(args[ai].span, "expected a function value"),
                    );
                }
            }
            hargs.push(ha);
        }

        // 5b. Normalize source arguments to the callee's parameter slots.
        // A variadic tail occupies exactly one array slot in the ABI, even
        // when empty. Pack once here so direct, method and parallel calls use
        // identical argument ordering and ordinary array ownership rules.
        // A call through a requirement has the same complete argument
        // vector as a direct call. Otherwise a missing default shifts the
        // native parameters of every implementation, including witnesses.
        let needs_argument_slots = matches!(&target,
            CallTarget::Direct { def_id, .. }
            | CallTarget::GenericTrait { method_def: def_id, .. }
            | CallTarget::TraitConformance { method_def: def_id, .. }
            | CallTarget::ExistentialWitness { method_def: def_id, .. }
                if WellKnown::from_def_id(*def_id).is_none_or(WellKnown::takes_all_arguments));
        let variadic = sig.params.last().is_some_and(|p| p.is_variadic);
        if variadic || (needs_argument_slots && hargs.len() < sig.params.len()) {
            let mut full_hargs: Vec<Option<HirExpr>> = vec![None; sig.params.len()];
            let mut tail = Vec::new();
            for (ha, &pi) in hargs.into_iter().zip(param_mapping.iter()) {
                if variadic && pi + 1 == sig.params.len() {
                    tail.push(ha);
                } else if let Some(slot) = full_hargs.get_mut(pi) {
                    *slot = Some(ha);
                }
            }
            if let (Some(p), Some(slot)) = (sig.params.last(), full_hargs.last_mut())
                && p.is_variadic
            {
                let ty = self
                    .where_env
                    .normalize(self.ctx, &p.ty.substitute(&subst, self_ty));
                *slot = Some(HirExpr {
                    kind: HirExprKind::ArrayLit(tail),
                    ty,
                    span,
                });
            }
            let mut ordered = Vec::with_capacity(sig.params.len());
            for (pi, slot) in full_hargs.into_iter().enumerate() {
                if let Some(ha) = slot {
                    ordered.push(ha);
                } else {
                    let p = &sig.params[pi];
                    let pty = self
                        .where_env
                        .normalize(self.ctx, &p.ty.substitute(&subst, self_ty));
                    let default_hir = if let Some(cv) = &p.default_const {
                        HirExpr::from_const(cv, pty, span)
                    } else {
                        // Its declaration has the error, or this call stands
                        // in a constant, which cannot call the function.
                        HirExpr {
                            kind: HirExprKind::Error,
                            ty: pty,
                            span,
                        }
                    };
                    ordered.push(default_hir);
                }
            }
            hargs = ordered;
        }

        // The checker knows the owner even when it cannot be recovered
        // from the result or argument types (e.g. Factory<Int>.name()).
        if let CallTarget::Direct {
            static_receiver, ..
        } = &mut target
            && hrec.is_none()
            && let Some(owner) = &sig.owner_ty
        {
            let resolved = self
                .where_env
                .normalize(self.ctx, &owner.substitute(&subst, self_ty));
            *static_receiver = Some(Box::new(resolved));
        }
        let resolved_targs = self.validate_callable(&sig, &subst, self_ty, span);
        if resolved_targs.iter().any(Ty::is_error) {
            return HirExpr::error(span);
        }

        match &mut target {
            CallTarget::Direct {
                type_args,
                static_receiver,
                ..
            } => {
                *type_args = resolved_targs;
                if sig.is_static
                    && let Some(owner) = static_receiver.as_deref()
                {
                    self.check_static_bounds(&sig, owner, &subst, span);
                }
            }
            CallTarget::TraitConformance { type_args, .. }
            | CallTarget::GenericTrait { type_args, .. } => {
                *type_args = resolved_targs;
            }
            _ => {}
        }

        let ret_ty = self
            .where_env
            .normalize(self.ctx, &sig.ret_ty.substitute(&subst, self_ty));

        HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: hrec.map(Box::new),
                target,
                args: hargs,
            },
            ty: ret_ty,
            span,
        }
    }

    fn check_static_bounds(
        &mut self,
        sig: &FuncSig,
        owner: &Ty,
        subst: &HashMap<TypeParamId, Ty>,
        span: Span,
    ) {
        for param in sig.outer_generics(self.ctx) {
            if !subst.contains_key(&param.id) {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot infer generic type parameter `{}` for `{}`",
                        param.name, sig.callable_key
                    ))
                    .with_code("E0367")
                    .with_primary_label(span, "supply the type arguments before the dot"),
                );
            }
        }
        if let Some(def) = owner.nominal_def() {
            let params = self.ctx.nominal_generics(def).to_vec();
            let args = match owner {
                Ty::Struct { args, .. }
                | Ty::Class { args, .. }
                | Ty::Enum { args, .. }
                | Ty::Opaque { args, .. } => args,
                _ => return,
            };
            self.check_generic_param_bounds(&self.ctx.def_name(def), &params, args, span);
        }
    }

    /// Both calling a function and storing a reference to it require a
    /// concrete specialization satisfying its owner and method constraints.
    fn validate_callable(
        &mut self,
        sig: &FuncSig,
        subst: &HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
        span: Span,
    ) -> Vec<Ty> {
        self.check_inherent_impl_bounds(sig, subst, self_ty, span);
        let mut resolved = Vec::with_capacity(sig.generics.len());
        for gp in &sig.generics {
            match subst.get(&gp.id) {
                Some(ty) if !ty.contains_infer() && !self.unbound_parameter(gp.id, ty) => {
                    resolved.push(ty.clone());
                }
                _ => {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot infer generic type parameter `{}` in call to `{}`",
                            gp.name, sig.callable_key
                        ))
                        .with_code("E0367")
                        .with_primary_label(
                            span,
                            format!(
                                "type parameter `{}` is ambiguous. Add a type annotation or pass a typed factory",
                                gp.name
                            ),
                        )
                        .with_hint(
                            mentions_unbound_param(&sig.ret_ty, std::slice::from_ref(gp)).then_some(
                                "name the result with its type before using it, as in `let value: Result<Item, JsonError> = json.decode(text)`",
                            ),
                        ),
                    );
                    resolved.push(Ty::Error);
                }
            }
        }
        if !resolved.is_empty() {
            self.check_generic_param_bounds(
                &sig.callable_key.to_string(),
                &sig.generics,
                &resolved,
                span,
            );
        }

        let owner_predicates = sig
            .impl_id
            .and_then(|id| self.ctx.impls.get(&id))
            .filter(|owner| owner.trait_def.is_none())
            .into_iter()
            .flat_map(|owner| &owner.where_predicates);
        for pred in owner_predicates.chain(&sig.where_predicates) {
            match pred {
                crate::hir::HirWherePredicate::Equal { lhs, rhs } => {
                    let nl = self
                        .where_env
                        .normalize(self.ctx, &lhs.substitute(subst, self_ty));
                    let nr = self
                        .where_env
                        .normalize(self.ctx, &rhs.substitute(subst, self_ty));
                    if !nl.is_error()
                        && !nr.is_error()
                        && !nl.contains_infer()
                        && !nr.contains_infer()
                        && !self.where_env.are_equal(self.ctx, &nl, &nr)
                    {
                        let walked = WellKnown::Iterable.def_id();
                        if crate::ranges::report_walk(self.ctx, &nl, walked, span, self.bag) {
                            continue;
                        }
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "`where` equality constraint not satisfied in call to `{}`: `{}` = `{}` does not equal `{}` = `{}`",
                                sig.callable_key,
                                self.ctx.display_ty(lhs),
                                self.ctx.display_ty(&nl),
                                self.ctx.display_ty(rhs),
                                self.ctx.display_ty(&nr),
                            ))
                            .with_code("E0369")
                            .with_primary_label(
                                span,
                                format!(
                                    "expected `{}` == `{}`",
                                    self.ctx.display_ty(&nl),
                                    self.ctx.display_ty(&nr)
                                ),
                            ),
                        );
                    }
                }
                crate::hir::HirWherePredicate::Bound { ty, trait_def } => {
                    let nt = self
                        .where_env
                        .normalize(self.ctx, &ty.substitute(subst, self_ty));
                    if !nt.is_error()
                        && !nt.contains_infer()
                        && !satisfies_trait(self.ctx, &nt, *trait_def, &self.where_env)
                    {
                        if crate::ranges::report_walk(self.ctx, &nt, *trait_def, span, self.bag) {
                            continue;
                        }
                        let mut diag = Diagnostic::error(format!(
                                "`where` bound not satisfied in call to `{}`: `{}` (`{}`) does not conform to `{}`",
                                sig.callable_key,
                                self.ctx.display_ty(ty),
                                self.ctx.display_ty(&nt),
                                self.ctx.def_name(*trait_def),
                            ))
                            .with_code("E0369")
                            .with_primary_label(
                                span,
                                format!(
                                    "`{}` does not conform to `{}`",
                                    self.ctx.display_ty(&nt),
                                    self.ctx.def_name(*trait_def)
                                ),
                            );
                        if *trait_def == WellKnown::Send.def_id() {
                            diag = self.ctx.explain_missing_send(diag, &nt, &self.where_env);
                        }
                        self.bag.emit(diag);
                    }
                }
            }
        }

        resolved
    }

    fn check_indirect_call(
        &mut self,
        fn_expr: HirExpr,
        type_arg_count: usize,
        args: &[CallArg],
        arg_labels: &[Option<String>],
        span: Span,
    ) -> HirExpr {
        let fn_ty = self.where_env.normalize(self.ctx, &fn_expr.ty);
        match fn_ty {
            Ty::Fn { params, ret, .. } => {
                self.check_explicit_type_arg_arity("function value", 0, type_arg_count, span);
                if params.len() != args.len() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "function value expects {} argument(s), found {}",
                            params.len(),
                            args.len()
                        ))
                        .with_code("E0236")
                        .with_primary_label(span, "wrong number of arguments"),
                    );
                }
                let mut hargs = Vec::with_capacity(args.len());
                for (i, a) in args.iter().enumerate() {
                    if let Some(lbl) = &arg_labels[i] {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "unexpected argument label `{lbl}:` when calling a function value"
                            ))
                            .with_code("E0236")
                            .with_primary_label(
                                a.span,
                                "function values take unlabeled positional arguments",
                            ),
                        );
                    }
                    let exp = params.get(i);
                    let ha = self.check_call_arg(a, exp);
                    if let Some(pt) = exp {
                        self.check_argument_fits(pt, &ha, a, "argument");
                    }
                    hargs.push(ha);
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: Some(Box::new(fn_expr)),
                        receiver: None,
                        target: CallTarget::Indirect,
                        args: hargs,
                    },
                    ty: *ret,
                    span,
                }
            }
            other if other.contains_error() => HirExpr::error(span),
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot call value of non-function type `{}`",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0359")
                    .with_primary_label(span, "not callable"),
                );
                HirExpr::error(span)
            }
        }
    }

    /// A recursive call can forward the enclosing function's own T. A
    /// same-ID placeholder from the callee alone supplies no evidence.
    fn unbound_parameter(&self, parameter: TypeParamId, actual: &Ty) -> bool {
        matches!(actual, Ty::Param { id, .. } if *id == parameter && !self.type_params.bounds.contains_key(id))
    }

    fn unify_into_subst(&self, pat: &Ty, actual: &Ty, subst: &mut HashMap<TypeParamId, Ty>) {
        if actual.is_error() || matches!(actual, Ty::Infer(_)) {
            return;
        }
        match (pat, actual) {
            (Ty::Param { id, .. }, _) if self.unbound_parameter(*id, actual) => {}
            (Ty::Param { id, .. }, act) => {
                // A contextual result can be partial. For instance, `f { g() }?`
                // supplies `Result<_, E>` before the body establishes both
                // types. Use the actual result so propagation checks its error
                // against E. A complete binding stays fixed for later arguments.
                subst
                    .entry(*id)
                    .and_modify(|bound| {
                        if bound.contains_infer() && !act.contains_infer() {
                            *bound = act.clone();
                        }
                    })
                    .or_insert_with(|| act.clone());
            }
            _ => {
                pat.all_parts(actual, &mut |p, a| {
                    self.unify_into_subst(p, a, subst);
                    true
                });
            }
        }
    }

    /// Whether a value can stand where another type is expected without a
    /// conversion. Errors and diverging paths fit anywhere.
    fn is_assignable(&self, expected: &Ty, actual: &Ty) -> bool {
        let expected = self.where_env.normalize(self.ctx, expected);
        let actual = self.where_env.normalize(self.ctx, actual);
        expected.is_error()
            || actual.is_error()
            || actual.is_never()
            || matches!(expected, Ty::Infer(_))
            || ((expected.contains_infer() || expected.contains_error() || actual.contains_error())
                && ty_matches_with_infer(&expected, &actual))
            || self.where_env.are_equal(self.ctx, &expected, &actual)
    }

    fn check_assignable(&mut self, expected: &Ty, actual: &Ty, span: Span, context: &str) {
        self.check_assignable_or(expected, actual, span, context, Vec::new());
    }

    /// `edits` would repair a mismatch between `T?` and `T`.
    fn check_assignable_or(
        &mut self,
        expected: &Ty,
        actual: &Ty,
        span: Span,
        context: &str,
        edits: Vec<TextEdit>,
    ) {
        let ne = self.where_env.normalize(self.ctx, expected);
        let na = self.where_env.normalize(self.ctx, actual);
        if self.is_assignable(&ne, &na) {
            return;
        }
        // Existential boxing coercion: concrete `T` -> `any Trait [& Send]`!
        if let Ty::Existential { traits, is_send } = &ne {
            // Narrowing an existing box projects its witness table. It does
            // not require the erased type itself to implement Self methods.
            let all_traits = match &na {
                Ty::Existential { traits: held, .. } => {
                    let available = crate::traits::erased_bounds(self.ctx, held);
                    traits.iter().all(|t| available.contains(t))
                }
                _ => traits
                    .iter()
                    .all(|&t| satisfies_trait(self.ctx, &na, t, &self.where_env)),
            };
            let send_ok = !*is_send
                || satisfies_trait(self.ctx, &na, WellKnown::Send.def_id(), &self.where_env);
            if all_traits && send_ok {
                return;
            }
            if all_traits && !send_ok {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot erase `{}` to `{}`: type does not conform to `Send`",
                        self.ctx.display_ty(&na),
                        self.ctx.display_ty(&ne)
                    ))
                    .with_code("E0370")
                    .with_primary_label(span, "erased existential requires `Send`"),
                );
                return;
            }
        }

        // Helpful message when returning plain `T` from a function expecting `Result<T, E>`!
        if let Ty::Result { ok, .. } = &ne
            && self.where_env.are_equal(self.ctx, ok, &na)
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "type mismatch in {context}: expected `{}`, found `{}` (Finch does not implicitly wrap values in `.ok(...)`)",
                    self.ctx.display_ty(&ne),
                    self.ctx.display_ty(&na)
                ))
                .with_code("E0371")
                .with_primary_label(span, format!("wrap with `.ok(...)` to return `{}`", self.ctx.display_ty(&ne))),
            );
            return;
        }

        // During propagation only the error may be known. Name the
        // conflicting payload rather than printing a solver variable.
        let (part, expected, actual) = match (&ne, &na) {
            (Ty::Result { ok, err }, Ty::Result { err: found, .. })
                if matches!(ok.as_ref(), Ty::Infer(_)) && !err.contains_infer() =>
            {
                ("error type ", err.as_ref(), found.as_ref())
            }
            (Ty::Result { ok, err }, Ty::Result { ok: found, .. })
                if matches!(err.as_ref(), Ty::Infer(_)) && !ok.contains_infer() =>
            {
                ("success type ", ok.as_ref(), found.as_ref())
            }
            _ => ("", &ne, &na),
        };
        let payload =
            matches!(&ne, Ty::Optional(inner) if self.where_env.are_equal(self.ctx, inner, &na));
        let optional =
            matches!(&na, Ty::Optional(inner) if self.where_env.are_equal(self.ctx, inner, &ne));
        let detail = format!(
            "expected {part}`{}`, found `{}`",
            self.ctx.display_ty(expected),
            self.ctx.display_ty(actual)
        );
        let error = Diagnostic::error(format!("type mismatch in {context}: {detail}"))
            .with_code("E0371")
            .with_primary_label(span, detail);
        let error = error.with_hint(hints::duration(expected, actual));
        self.bag
            .emit(wrapping::explain(error, &ne, payload, optional, edits));
    }
}

fn is_absent_literal(value: &HirExpr) -> bool {
    matches!(value.kind, HirExprKind::NilLit)
        || matches!(value.kind, HirExprKind::EnumUnit {enum_def, tag: 0} if enum_def == WellKnown::Optional.def_id())
}

fn presence_test(value: HirExpr, is_some: bool, span: Span) -> HirExpr {
    let (field_index, name) = if is_some {
        (0, "isSome")
    } else {
        (1, "isNone")
    };
    HirExpr {
        kind: HirExprKind::FieldAccess {
            receiver: Box::new(value),
            field_index,
            field_name: name.to_string(),
            is_class_field: false,
            is_weak: false,
        },
        ty: Ty::Bool,
        span,
    }
}

/// Binary and compound forms have exactly the same operand restrictions.
fn array_addition_help(op: BinaryOp, lhs: &Ty, rhs: &Ty) -> Option<&'static str> {
    let (BinaryOp::Add, Ty::Array(element)) = (op, lhs) else {
        return None;
    };
    if lhs == rhs {
        Some("use `items.appending(contentsOf: more)` to combine two arrays")
    } else if element.as_ref() == rhs {
        Some("use `items.appending(value)` to add one element")
    } else {
        None
    }
}

fn supports_arithmetic(op: BinaryOp, ty: &Ty) -> bool {
    match ty {
        Ty::Float64 => matches!(
            op,
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div
        ),
        Ty::String => op == BinaryOp::Add,
        _ => ty.is_int(),
    }
}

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
