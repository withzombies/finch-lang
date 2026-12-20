//! Bidirectional type inference, constant expression evaluator, expression/statement
//! checking, and HIR construction (`guide/src/basics.md`, `guide/src/enums-and-matching.md`, `guide/src/error-handling.md`,
//! `guide/src/structs-and-classes.md`, `guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::{
    self, AssignTarget, BinaryOp, Block, CallArg, Expr, ExprKind, IfCondition, OptionalMember,
    PatLiteral, Pattern, PatternKind, SelectorLabel, Stmt, StmtKind, StringPart, UnaryOp,
};

use crate::assoc::WhereEnv;
use crate::collect::{
    FieldInfo, FuncSig, FunctionBodies, SemaContext, generic_args, resolve_type_expr,
};
use crate::definite_init::{check_function_definite_init, statement_diverges};
use crate::exhaustiveness::check_match_exhaustiveness;
use crate::hir::{
    CallTarget, CaptureMode, ConstValue, FuncKind, HirAssignTarget, HirBlock, HirClass,
    HirClosureCapture, HirCondition, HirEnum, HirExpr, HirExprKind, HirField, HirFunction, HirImpl,
    HirLocal, HirMatchArm, HirModule, HirModuleLet, HirParam, HirPatLiteral, HirPattern,
    HirPatternKind, HirStmt, HirStmtKind, HirStringPart, HirStruct, HirTrait, HirTypeAlias,
    NumericConversion,
};
use crate::ids::{
    CallableKey, ClosureId, DefId, LocalId, ModuleId, PackageId, TypeParamId, WellKnown,
};
use crate::resolve::{
    FreeCallResolution, emit_label_mismatch, match_call_arguments, match_call_labels,
    resolve_qualified_call, resolve_selector_in_list, resolve_unqualified_call,
};
use crate::traits::{
    TraitMethod, builtin_iterable_item, check_existential_object_safety, find_conformance,
    lookup_trait_method_on_ty, satisfies_trait,
};
use crate::ty::{IntKind, TupleFieldTy, Ty};

mod or_patterns;
mod patterns;
mod properties;
mod results;

use results::CallContext;

/// Evaluates all constant expressions (module `let` constants, field defaults, parameter defaults)
/// and type-checks every function, method, initializer, and computed property, producing the
/// complete `BTreeMap<ModuleId, HirModule>`.
pub fn check_all_bodies(
    ctx: &mut SemaContext,
    bodies: &FunctionBodies<'_>,
    bag: &mut DiagnosticBag,
) -> BTreeMap<ModuleId, HirModule> {
    // Step 1: Evaluate constant expressions on module `let`s, struct/class field defaults, and param defaults.
    eval_all_module_lets_and_defaults(ctx, bag);

    // Step 2: Build typed HIR for each user module in topological order.
    let order = ctx.topo_order.clone();
    let mut hir_modules = BTreeMap::new();

    for mid in order {
        let Some(scope) = ctx.modules.get(&mid).cloned() else {
            continue;
        };

        // Check module lets
        let mut module_lets = Vec::new();
        let ml_ids: Vec<DefId> = ctx
            .module_lets
            .values()
            .filter(|m| m.module_id == mid)
            .map(|m| m.def_id)
            .collect();
        for ml_id in ml_ids {
            let ml = ctx.module_lets[&ml_id].clone();
            let init_hir =
                check_standalone_expr(ctx, mid, &ml.ast_init, ml.annotated_ty.as_ref(), bag);
            let final_ty = ml
                .annotated_ty
                .clone()
                .unwrap_or_else(|| init_hir.ty.clone());
            if let Some(slot) = ctx.module_lets.get_mut(&ml_id) {
                slot.ty = final_ty.clone();
            }
            // Handle identity is determined after resolution. Recognizing
            // spelling during constant evaluation would also allow a user
            // function named Atomic or Service to initialize global state.
            let mut const_val = ml.const_val;
            if let HirExprKind::Call {
                target: CallTarget::Direct { def_id, .. },
                ..
            } = &init_hir.kind
            {
                match WellKnown::from_def_id(*def_id) {
                    Some(WellKnown::Atomic) => {
                        let mut initializer = &ml.ast_init;
                        while let ExprKind::Grouped(inner) = &initializer.kind {
                            initializer = inner;
                        }
                        if let ExprKind::Call { args, .. } = &initializer.kind
                            && let [input] = args.as_slice()
                            && let Ok(ConstValue::Int { value, .. }) = eval_const_expr(
                                ctx,
                                mid,
                                &input.value,
                                Some(&Ty::int()),
                                &mut HashSet::new(),
                                bag,
                            )
                            && let Ok(init) = i64::try_from(value)
                        {
                            const_val = Some(ConstValue::ModuleAtomic { init });
                        }
                    }
                    Some(WellKnown::Service) => {
                        if let Ty::Opaque { args, .. } = &final_ty
                            && let [state_ty] = args.as_slice()
                        {
                            const_val = Some(ConstValue::ModuleService {
                                state_ty: state_ty.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            module_lets.push(HirModuleLet {
                def_id: ml.def_id,
                module_id: mid,
                name: ml.name,
                vis: ml.vis,
                ty: final_ty,
                const_val,
                init: init_hir,
                span: ml.span,
            });
        }

        // Check structs (including computed properties & field defaults)
        let mut structs = Vec::new();
        let s_ids: Vec<DefId> = ctx
            .structs
            .values()
            .filter(|s| s.module_id == mid)
            .map(|s| s.def_id)
            .collect();
        for sid in s_ids {
            let s = ctx.structs[&sid].clone();
            let self_ty = Ty::Struct {
                def: sid,
                args: generic_args(&s.generics),
            };
            let fields = check_fields(ctx, mid, s.fields, &self_ty, bag);
            let computed_props = s
                .computed_props
                .into_iter()
                .map(|cp| {
                    let sig = cp.getter_signature(mid, scope.package_id, &self_ty, &s.generics);
                    check_callable(ctx, bodies, sig, None, bag)
                })
                .collect();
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
        let c_ids: Vec<DefId> = ctx
            .classes
            .values()
            .filter(|c| c.module_id == mid)
            .map(|c| c.def_id)
            .collect();
        for cid in c_ids {
            let c = ctx.classes[&cid].clone();
            let self_ty = Ty::Class {
                def: cid,
                args: generic_args(&c.generics),
            };
            let fields = check_fields(ctx, mid, c.fields, &self_ty, bag);
            let computed_props = c
                .computed_props
                .into_iter()
                .map(|cp| {
                    let sig = cp.getter_signature(mid, scope.package_id, &self_ty, &c.generics);
                    check_callable(ctx, bodies, sig, None, bag)
                })
                .collect();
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
        let t_ids: Vec<DefId> = ctx
            .traits
            .values()
            .filter(|t| t.module_id == mid)
            .map(|t| t.def_id)
            .collect();
        for tid in t_ids {
            let t = ctx.traits[&tid].clone();
            let mut methods = Vec::new();
            for &mdef in &t.methods {
                let hf = check_function_body(ctx, bodies, mdef, Some(tid), bag);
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
        let mod_impls: Vec<crate::collect::ImplInfo> = ctx
            .impls
            .values()
            .filter(|i| i.module_id == mid)
            .cloned()
            .collect();
        for imp in mod_impls {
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

    hir_modules
}

// ============================================================================
// Constant Expression Evaluator (`guide/src/basics.md`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`)
// ============================================================================

fn eval_all_module_lets_and_defaults(ctx: &mut SemaContext, bag: &mut DiagnosticBag) {
    // 1. Evaluate module `let` bindings (constant expressions or direct Atomic/Service constructors).
    let ml_ids: Vec<DefId> = ctx.module_lets.keys().copied().collect();
    let mut visiting = HashSet::new();
    for ml_id in ml_ids {
        eval_module_let_const(ctx, ml_id, &mut visiting, bag);
    }

    // 2. Evaluate default arguments on all Finch-sourced functions/methods/inits (must be constant expressions!).
    let f_ids: Vec<DefId> = ctx
        .funcs
        .values()
        .filter(|f| {
            // The memberwise initializer reuses field expressions. They are
            // checked in the declaring type and evaluated once per instance,
            // including mutable collections such as an actor's empty mailbox.
            f.def_id.raw() >= WellKnown::FIRST_USER_DEF
                && !matches!(
                    f.kind,
                    FuncKind::SynthesizedCopy | FuncKind::SynthesizedInit
                )
        })
        .map(|f| f.def_id)
        .collect();
    for f_id in f_ids {
        let sig = ctx.funcs[&f_id].clone();
        let mut new_consts = Vec::new();
        for (idx, p) in sig.params.iter().enumerate() {
            if let Some(expr) = &p.default_expr {
                match eval_const_expr(
                    ctx,
                    sig.module_id,
                    expr,
                    Some(&p.ty),
                    &mut HashSet::new(),
                    bag,
                ) {
                    Ok(cv) => {
                        // A constant can still have the wrong type. Check in the
                        // declaring module, before a caller can shadow its names.
                        check_standalone_expr(ctx, sig.module_id, expr, Some(&p.ty), bag);
                        new_consts.push((idx, Some(cv)));
                    }
                    Err(msg) => {
                        bag.emit(
                            Diagnostic::error(format!(
                                "default argument for parameter `{}` must be a compile-time constant: {msg}",
                                p.int_name
                            ))
                            .with_code("E0301")
                            .with_primary_label(expr.span, msg),
                        );
                        new_consts.push((idx, None));
                    }
                }
            }
        }
        if let Some(fmut) = ctx.funcs.get_mut(&f_id) {
            for (idx, cv) in new_consts {
                fmut.params[idx].default_const = cv;
            }
        }
    }

    // 3. Evaluate field defaults on structs & classes.
    let s_ids: Vec<DefId> = ctx.structs.keys().copied().collect();
    for sid in s_ids {
        let s = ctx.structs[&sid].clone();
        let mut updates = Vec::new();
        for (idx, f) in s.fields.iter().enumerate() {
            if let Some(expr) = &f.default_expr {
                match eval_const_expr(
                    ctx,
                    s.module_id,
                    expr,
                    Some(&f.ty),
                    &mut HashSet::new(),
                    bag,
                ) {
                    Ok(cv) => updates.push((idx, Some(cv))),
                    Err(msg) => {
                        bag.emit(
                            Diagnostic::error(format!(
                                "default value for field `{}` must be a compile-time constant: {msg}",
                                f.name
                            ))
                            .with_code("E0301")
                            .with_primary_label(expr.span, msg),
                        );
                    }
                }
            }
        }
        if let Some(smut) = ctx.structs.get_mut(&sid) {
            for (idx, cv) in updates {
                smut.fields[idx].default_const = cv;
            }
        }
    }
}

fn eval_module_let_const(
    ctx: &mut SemaContext,
    ml_id: DefId,
    visiting: &mut HashSet<DefId>,
    bag: &mut DiagnosticBag,
) -> Option<ConstValue> {
    if let Some(existing) = ctx
        .module_lets
        .get(&ml_id)
        .and_then(|m| m.const_val.clone())
    {
        return Some(existing);
    }
    if !visiting.insert(ml_id) {
        let span = ctx.module_lets[&ml_id].span;
        bag.emit(
            Diagnostic::error("cyclic module binding initialization")
                .with_code("E0302")
                .with_primary_label(span, "depends on itself"),
        );
        return None;
    }
    let ml = ctx.module_lets[&ml_id].clone();
    // Module `let` may be a compile-time constant OR `Atomic(const)` / `Service<State>()`
    let result = eval_const_expr(
        ctx,
        ml.module_id,
        &ml.ast_init,
        ml.annotated_ty.as_ref(),
        visiting,
        bag,
    );
    visiting.remove(&ml_id);
    let slot = ctx.module_lets.get_mut(&ml_id)?;
    match result {
        Ok(cv) => {
            if slot.ty.is_error() {
                slot.ty = const_val_ty(&cv);
            }
            slot.const_val = Some(cv.clone());
            Some(cv)
        }
        Err(reason) => {
            slot.const_error = Some(reason);
            None
        }
    }
}

fn const_val_ty(cv: &ConstValue) -> Ty {
    match cv {
        ConstValue::Void => Ty::Void,
        ConstValue::Bool(_) => Ty::Bool,
        ConstValue::Int { kind, .. } => Ty::Int(*kind),
        ConstValue::FloatBits(_) => Ty::Float64,
        ConstValue::String(_) => Ty::String,
        ConstValue::Tuple(elems) => Ty::Tuple(
            elems
                .iter()
                .map(|e| TupleFieldTy {
                    label: None,
                    ty: const_val_ty(e),
                })
                .collect(),
        ),
        ConstValue::Nil => Ty::optional(Ty::Error),
        ConstValue::OptionalSome(value) => Ty::optional(const_val_ty(value)),
        ConstValue::EmptyArray => Ty::Array(Box::new(Ty::Error)),
        ConstValue::EnumUnit { enum_def, .. } => Ty::Enum {
            def: *enum_def,
            args: vec![],
        },
        ConstValue::ModuleAtomic { .. } => {
            Ty::well_known_opaque(WellKnown::Atomic, vec![Ty::int()])
        }
        ConstValue::ModuleService { state_ty } => {
            Ty::well_known_opaque(WellKnown::Service, vec![state_ty.clone()])
        }
    }
}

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

fn integer_literal(kind: IntKind, magnitude: u128, negative: bool) -> Result<i128, String> {
    kind.literal_value(magnitude, negative).ok_or_else(|| {
        let sign = if negative { "-" } else { "" };
        format!("integer literal `{sign}{magnitude}` overflows `{kind}`")
    })
}

/// Evaluates `expr` as a compile-time constant, diagnosing integer overflow or runtime calls.
pub fn eval_const_expr(
    ctx: &mut SemaContext,
    mid: ModuleId,
    expr: &Expr,
    expected: Option<&Ty>,
    visiting: &mut HashSet<DefId>,
    bag: &mut DiagnosticBag,
) -> Result<ConstValue, String> {
    let target_int_kind = match expected {
        Some(Ty::Int(k)) => *k,
        _ => IntKind::Int,
    };

    match &expr.kind {
        ExprKind::Grouped(inner) => eval_const_expr(ctx, mid, inner, expected, visiting, bag),
        ExprKind::FieldAccess { receiver, field } => {
            let (kind, value) = integer_limit(ctx, mid, receiver, field)
                .ok_or_else(|| "expression is not a compile-time constant".to_string())?;
            Ok(ConstValue::Int { kind, value })
        }
        ExprKind::IntLit { value, .. } => Ok(ConstValue::Int {
            kind: target_int_kind,
            value: integer_literal(target_int_kind, *value, false)?,
        }),
        ExprKind::FloatLit { raw } => {
            let clean = raw.replace('_', "");
            let val: f64 = clean
                .parse()
                .map_err(|_| format!("invalid float literal `{raw}`"))?;
            Ok(ConstValue::FloatBits(val.to_bits()))
        }
        ExprKind::BoolLit(b) => Ok(ConstValue::Bool(*b)),
        ExprKind::StringLit(s) => Ok(ConstValue::String(s.clone())),
        ExprKind::ArrayLit(elements)
            if elements.is_empty() && matches!(expected, Some(Ty::Array(_))) =>
        {
            Ok(ConstValue::EmptyArray)
        }
        ExprKind::NilLit => Ok(ConstValue::Nil),
        ExprKind::Tuple(elems) => {
            if elems.is_empty() {
                return Ok(ConstValue::Void);
            }
            let mut vals = Vec::with_capacity(elems.len());
            for (index, e) in elems.iter().enumerate() {
                let elem_ty = match expected {
                    Some(Ty::Tuple(fields)) => fields.get(index).map(|field| &field.ty),
                    _ => None,
                };
                vals.push(eval_const_expr(ctx, mid, &e.value, elem_ty, visiting, bag)?);
            }
            Ok(ConstValue::Tuple(vals))
        }
        ExprKind::Ident(ident) => {
            // Look up constant module `let` in current module.
            if let Some(&ml_id) = ctx
                .modules
                .get(&mid)
                .and_then(|m| m.values.get(&ident.name))
            {
                if ctx.module_lets[&ml_id].is_var {
                    return Err(format!(
                        "cannot reference mutable binding `{}` in a constant expression",
                        ident.name
                    ));
                }
                if let Some(cv) = eval_module_let_const(ctx, ml_id, visiting, bag) {
                    return Ok(cv);
                }
                return Err(format!(
                    "binding `{}` does not have a compile-time constant value",
                    ident.name
                ));
            }
            Err(format!("non-constant identifier `{}`", ident.name))
        }
        ExprKind::Unary { op, operand } => {
            if *op == UnaryOp::Neg
                && let ExprKind::IntLit { value, .. } = operand.kind
            {
                let value = integer_literal(target_int_kind, value, true)?;
                return Ok(ConstValue::Int {
                    kind: target_int_kind,
                    value,
                });
            }
            let v = eval_const_expr(ctx, mid, operand, expected, visiting, bag)?;
            match (op, v) {
                (UnaryOp::Neg, ConstValue::Int { kind, value }) => {
                    let neg = value.checked_neg().ok_or("integer overflow in negation")?;
                    if !kind.fits_i128(neg) {
                        return Err(format!("negation overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: neg })
                }
                (UnaryOp::Not, ConstValue::Bool(b)) => Ok(ConstValue::Bool(!b)),
                _ => Err("unsupported unary operator in constant expression".to_string()),
            }
        }
        ExprKind::Binary { op, lhs, rhs } => {
            let lv = eval_const_expr(ctx, mid, lhs, expected, visiting, bag)?;
            // Mirror check_binary and check_comparison. The result of a
            // comparison is Bool, but its operands may be e.g. UInt8.
            let lhs_ty = const_val_ty(&lv);
            let rv = eval_const_expr(ctx, mid, rhs, Some(&lhs_ty), visiting, bag)?;
            match (op, lv, rv) {
                (
                    BinaryOp::Add,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    let sum = a.checked_add(b).ok_or("integer overflow in addition")?;
                    if !kind.fits_i128(sum) {
                        return Err(format!("constant addition overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: sum })
                }
                (
                    BinaryOp::Sub,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    let diff = a.checked_sub(b).ok_or("integer overflow in subtraction")?;
                    if !kind.fits_i128(diff) {
                        return Err(format!("constant subtraction overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: diff })
                }
                (
                    BinaryOp::Mul,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    let prod = a
                        .checked_mul(b)
                        .ok_or("integer overflow in multiplication")?;
                    if !kind.fits_i128(prod) {
                        return Err(format!("constant multiplication overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: prod })
                }
                (
                    BinaryOp::Div,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    if b == 0 {
                        return Err("division by zero in constant expression".to_string());
                    }
                    let q = a.checked_div(b).ok_or("integer overflow in division")?;
                    if !kind.fits_i128(q) {
                        return Err(format!("constant division overflows `{kind}`"));
                    }
                    Ok(ConstValue::Int { kind, value: q })
                }
                (
                    BinaryOp::Rem,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => {
                    if b == 0 {
                        return Err("remainder by zero in constant expression".to_string());
                    }
                    // Finch checks the quotient for both / and %. It can
                    // overflow the operand width even when a % b is zero.
                    if kind.is_signed() && a == kind.min_i128() && b == -1 {
                        return Err(format!("constant remainder overflows `{kind}`"));
                    }
                    let r = a.checked_rem(b).ok_or("integer overflow in remainder")?;
                    Ok(ConstValue::Int { kind, value: r })
                }
                (
                    BinaryOp::WrapAdd,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => Ok(ConstValue::Int {
                    kind,
                    value: kind.wrap_i128(a.wrapping_add(b)),
                }),
                (
                    BinaryOp::WrapSub,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => Ok(ConstValue::Int {
                    kind,
                    value: kind.wrap_i128(a.wrapping_sub(b)),
                }),
                (
                    BinaryOp::WrapMul,
                    ConstValue::Int { kind, value: a },
                    ConstValue::Int { value: b, .. },
                ) => Ok(ConstValue::Int {
                    kind,
                    value: kind.wrap_i128(a.wrapping_mul(b)),
                }),
                (BinaryOp::And, ConstValue::Bool(a), ConstValue::Bool(b)) => {
                    Ok(ConstValue::Bool(a && b))
                }
                (BinaryOp::Or, ConstValue::Bool(a), ConstValue::Bool(b)) => {
                    Ok(ConstValue::Bool(a || b))
                }
                (BinaryOp::Eq, a, b) => Ok(ConstValue::Bool(a == b)),
                (BinaryOp::Ne, a, b) => Ok(ConstValue::Bool(a != b)),
                _ => Err("unsupported binary operation in constant expression".to_string()),
            }
        }
        ExprKind::Call { callee, args, .. } => {
            if let ExprKind::Ident(name) = &callee.kind
                && let Some(kind) = IntKind::from_name(&name.name)
                && let [arg] = args.as_slice()
                && arg.label.is_none()
                && arg.move_span.is_none()
            {
                // An explicit conversion checks the result of its argument.
                // Its target must not narrow the arithmetic inside the call.
                let ConstValue::Int { value, .. } =
                    eval_const_expr(ctx, mid, &arg.value, None, visiting, bag)?
                else {
                    return Err("expected an integer constant".into());
                };
                if !kind.fits_i128(value) {
                    return Err(format!("integer conversion overflows `{kind}`"));
                }
                return Ok(ConstValue::Int { kind, value });
            }
            if let ExprKind::FieldAccess { receiver, field } = &callee.kind {
                let labels = args
                    .iter()
                    .map(|a| a.label.as_ref().map(|l| l.name.clone()))
                    .collect::<Vec<_>>();
                let op = ctx
                    .builtin_methods
                    .get("Int")
                    .into_iter()
                    .flatten()
                    .find_map(|id| {
                        let sig = ctx.funcs.get(id)?;
                        if field.name != sig.name || match_call_labels(sig, &labels).is_none() {
                            return None;
                        }
                        WellKnown::from_def_id(*id)
                    })
                    .ok_or("no matching constant integer method")?;
                let ConstValue::Int { kind, value } =
                    eval_const_expr(ctx, mid, receiver, None, visiting, bag)?
                else {
                    return Err("expected an integer receiver".into());
                };
                let argument = if let Some(arg) = args.first() {
                    let arg_kind = if op == WellKnown::IntSatPowMethod {
                        IntKind::UInt
                    } else {
                        kind
                    };
                    let ConstValue::Int {
                        kind: actual,
                        value,
                    } = eval_const_expr(
                        ctx,
                        mid,
                        &arg.value,
                        Some(&Ty::Int(arg_kind)),
                        visiting,
                        bag,
                    )?
                    else {
                        return Err("expected an integer argument".into());
                    };
                    if actual != arg_kind || arg.move_span.is_some() {
                        return Err(format!("expected a constant `{arg_kind}` argument"));
                    }
                    value
                } else {
                    0
                };
                let value = crate::saturation::fold(op, kind, value, argument)?;
                return Ok(ConstValue::Int { kind, value });
            }
            // Permit `.some(const)` in optional defaults (e.g. `let label: String? = .some("guest")`)!
            if let ExprKind::ImplicitMember(m) = &callee.kind
                && m.name == "some"
                && args.len() == 1
            {
                let inner_exp = match expected {
                    Some(Ty::Optional(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                let value = eval_const_expr(ctx, mid, &args[0].value, inner_exp, visiting, bag)?;
                return Ok(ConstValue::OptionalSome(Box::new(value)));
            }
            Err(
                "runtime function calls are not allowed in compile-time constant expressions"
                    .to_string(),
            )
        }
        ExprKind::ImplicitMember(m) if matches!(expected, Some(Ty::Enum { .. })) => {
            let Some(Ty::Enum { def, .. }) = expected else {
                return Err("a case needs a declared enum type".into());
            };
            let case = ctx
                .enums
                .get(def)
                .and_then(|info| info.cases.iter().find(|case| case.name == m.name))
                .ok_or_else(|| format!("no case {0} in {1}", m.name, ctx.def_name(*def)))?;
            if !case.payload.is_empty() {
                return Err(format!("case {} needs a payload", m.name));
            }
            Ok(ConstValue::EnumUnit {
                enum_def: *def,
                tag: case.tag,
            })
        }
        ExprKind::ImplicitMember(m) if m.name == "none" => Ok(ConstValue::Nil),
        _ => Err("expression is not a compile-time constant".to_string()),
    }
}

// ============================================================================
// Function & Expression Type Checker
// ============================================================================

struct FnChecker<'a> {
    ctx: &'a mut SemaContext,
    module_id: ModuleId,
    func_kind: FuncKind,
    where_env: WhereEnv,
    tp_scope: HashMap<String, TypeParamId>,
    tp_bounds: HashMap<TypeParamId, Vec<DefId>>,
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
    bag: &'a mut DiagnosticBag,
}

fn check_standalone_expr(
    ctx: &mut SemaContext,
    mid: ModuleId,
    expr: &Expr,
    expected: Option<&Ty>,
    bag: &mut DiagnosticBag,
) -> HirExpr {
    let mut checker = FnChecker {
        ctx,
        module_id: mid,
        func_kind: FuncKind::Free,
        where_env: WhereEnv::default(),
        tp_scope: HashMap::new(),
        tp_bounds: HashMap::new(),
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
        bag,
    };
    let value = checker.check_expr(expr, expected);
    if let Some(ty) = expected {
        checker.check_assignable(ty, &value.ty, expr.span, "initializer");
    }
    value
}

fn check_fields(
    ctx: &mut SemaContext,
    mid: ModuleId,
    fields: Vec<FieldInfo>,
    self_ty: &Ty,
    bag: &mut DiagnosticBag,
) -> Vec<HirField> {
    fields
        .into_iter()
        .map(|f| {
            let default_expr = f
                .default_expr
                .as_ref()
                .map(|e| check_standalone_expr(ctx, mid, e, Some(&f.ty), bag));
            if matches!(self_ty, Ty::Class { .. })
                && f.ty.is_noncopyable()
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
        })
        .collect()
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
    let all_generics = sig.outer_generics(ctx).iter().chain(&sig.generics);
    let tp_scope = all_generics
        .clone()
        .map(|g| (g.name.clone(), g.id))
        .collect();
    let tp_bounds = all_generics.map(|g| (g.id, g.bounds.clone())).collect();

    let mut checker = FnChecker {
        ctx,
        module_id: sig.module_id,
        func_kind: sig.kind,
        where_env,
        tp_scope,
        tp_bounds,
        self_ty: sig.owner_ty.clone(),
        in_trait,
        pending_returns: false,
        ret_ty: if sig.kind == FuncKind::Init {
            Ty::Void
        } else {
            sig.ret_ty.clone()
        },
        scopes: vec![HashMap::new()],
        locals: Vec::new(),
        closure_capture_frames: Vec::new(),
        next_infer: 1,
        optional_hints: Vec::new(),
        next_closure: 0,
        in_loop: false,
        bag,
    };

    if !sig.is_static && sig.kind != FuncKind::Init {
        checker.check_actor_reply(&sig.ret_ty, sig.span);
    }

    // Bind `self` for instance methods & initializers.
    if let Some(st) = &sig.owner_ty
        && (!sig.is_static || sig.kind == FuncKind::Init)
    {
        let self_loc = checker.alloc_local(
            "self".to_string(),
            st.clone(),
            sig.kind == FuncKind::Init,
            false,
            true,
            false,
            false,
            false,
            sig.span,
        );
        checker.bind_local("self", self_loc);
    }

    // Bind parameters.
    let mut hir_params = Vec::with_capacity(sig.params.len());
    for p in &sig.params {
        let loc = checker.alloc_local(
            p.int_name.clone(),
            p.ty.clone(),
            false,
            true,
            false,
            p.is_sending,
            false,
            false,
            p.span,
        );
        checker.bind_local(&p.int_name, loc);
        hir_params.push(HirParam {
            local_id: loc,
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
            checker.check_assignable(&sig.ret_ty, &tail.ty, tail.span, "return value");
        }
        checked
    });

    let hf = HirFunction {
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
    check_function_definite_init(ctx, &hf, bag);
    hf
}

impl<'a> FnChecker<'a> {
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

    #[allow(clippy::too_many_arguments)]
    fn alloc_local(
        &mut self,
        name: String,
        ty: Ty,
        is_var: bool,
        is_param: bool,
        is_self: bool,
        is_sending: bool,
        is_par_let: bool,
        par_let_propagates: bool,
        span: Span,
    ) -> LocalId {
        let id = LocalId::new(self.locals.len() as u32);
        self.locals.push(HirLocal {
            id,
            is_temporary: false,
            name,
            ty,
            is_var,
            is_param,
            is_self,
            is_sending,
            is_par_let,
            par_let_propagates,
            needs_mutable_box: false,
            span,
        });
        id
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

    fn check_block(&mut self, blk: &Block, expected: Option<&Ty>) -> HirBlock {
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
                let ann_ty = ty.as_ref().map(|te| {
                    resolve_type_expr(
                        self.ctx,
                        self.module_id,
                        te,
                        &self.tp_scope,
                        &self.tp_bounds,
                        self.self_ty.as_ref(),
                        self.in_trait,
                        self.bag,
                    )
                    .0
                });
                let hir_init = init.as_ref().map(|e| self.check_expr(e, ann_ty.as_ref()));
                let bind_ty = match (&ann_ty, &hir_init) {
                    (Some(a), Some(e)) => {
                        self.check_assignable(a, &e.ty, e.span, "initializer");
                        a.clone()
                    }
                    (Some(a), None) => a.clone(),
                    (None, Some(e)) => e.ty.clone(),
                    (None, None) => {
                        self.bag.emit(
                            Diagnostic::error("`let` declaration requires either a type annotation or an initializer")
                                .with_code("E0330")
                                .with_primary_label(stmt.span, "type cannot be inferred"),
                        );
                        Ty::Error
                    }
                };
                let hir_pat = self.check_pattern(pattern, &bind_ty, false);
                HirStmtKind::Let {
                    pattern: hir_pat,
                    init: hir_init,
                }
            }
            StmtKind::Var { pattern, ty, init } => {
                let ann_ty = ty.as_ref().map(|te| {
                    resolve_type_expr(
                        self.ctx,
                        self.module_id,
                        te,
                        &self.tp_scope,
                        &self.tp_bounds,
                        self.self_ty.as_ref(),
                        self.in_trait,
                        self.bag,
                    )
                    .0
                });
                let hir_init = init.as_ref().map(|e| self.check_expr(e, ann_ty.as_ref()));
                let bind_ty = match (&ann_ty, &hir_init) {
                    (Some(a), Some(e)) => {
                        self.check_assignable(a, &e.ty, e.span, "initializer");
                        a.clone()
                    }
                    (Some(a), None) => a.clone(),
                    (None, Some(e)) => e.ty.clone(),
                    (None, None) => {
                        self.bag.emit(
                            Diagnostic::error("`var` declaration requires either a type annotation or an initializer")
                                .with_code("E0330")
                                .with_primary_label(stmt.span, "type cannot be inferred"),
                        );
                        Ty::Error
                    }
                };
                let hir_pat = self.check_pattern(pattern, &bind_ty, true);
                HirStmtKind::Var {
                    pattern: hir_pat,
                    init: hir_init,
                }
            }
            StmtKind::ParLet {
                name,
                ty,
                init,
                propagates,
                propagate_span,
            } => {
                let ann_ty = ty.as_ref().map(|te| {
                    resolve_type_expr(
                        self.ctx,
                        self.module_id,
                        te,
                        &self.tp_scope,
                        &self.tp_bounds,
                        self.self_ty.as_ref(),
                        self.in_trait,
                        self.bag,
                    )
                    .0
                });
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
                let loc = self.alloc_local(
                    name.name.clone(),
                    final_ty,
                    false,
                    false,
                    false,
                    false,
                    true,
                    *propagates,
                    name.span,
                );
                self.bind_local(&name.name, loc);
                HirStmtKind::ParLet {
                    local: loc,
                    init: hir_init,
                    propagates: *propagates,
                    propagate_span: *propagate_span,
                }
            }
            StmtKind::Assign { target, op, value } => {
                let (hir_target, target_ty) = self.check_assign_target(target);
                let expected_val = if matches!(target_ty, Ty::Error | Ty::Infer(_)) {
                    None
                } else {
                    Some(&target_ty)
                };
                let hir_val = self.check_value(value, expected_val);
                if !target_ty.is_error() && !hir_val.ty.is_error() {
                    if let Some(binary) = op.binary() {
                        if matches!(hir_target, HirAssignTarget::Index { is_dict: true, .. }) {
                            self.bag.emit(
                                Diagnostic::error("a dictionary subscript reads an optional value")
                                    .with_code("E0331")
                                    .with_primary_label(stmt.span, "unwrap the current value or supply a default with `??` before assigning"),
                            );
                        } else if !supports_arithmetic(binary, &target_ty) {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "compound assignment is not defined for `{}`",
                                    self.ctx.display_ty(&target_ty)
                                ))
                                .with_code("E0331")
                                .with_primary_label(
                                    stmt.span,
                                    "unsupported operation on this target",
                                ),
                            );
                        }
                    }
                    self.check_assignable(&target_ty, &hir_val.ty, value.span, "assignment");
                }
                HirStmtKind::Assign {
                    target: hir_target,
                    op: *op,
                    value: hir_val,
                }
            }
            StmtKind::Return(opt_expr) => {
                let expected = if self.ret_ty == Ty::Void || self.ret_ty.is_error() {
                    None
                } else {
                    Some(self.ret_ty.clone())
                };
                let hir_expr = opt_expr
                    .as_ref()
                    .map(|e| self.check_expr(e, expected.as_ref()));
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
                        self.check_assignable(&expected_ty, &e.ty, e.span, "return value");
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

                let hir_else = self.check_block(else_body, None);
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
                let hir_body = self.check_block(body, None);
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
                let hir_body = self.check_block(body, None);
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
                let he = self.check_expr(expr, None);
                HirStmtKind::Expr(he)
            }
            StmtKind::Decl(_) | StmtKind::Error => return None,
        };

        Some(HirStmt {
            kind,
            span: stmt.span,
        })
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
                    name,
                    ty,
                    value,
                    span,
                } => {
                    let hv = match value {
                        Some(v) => self.check_expr(v, None),
                        None => {
                            let ident_expr = Expr {
                                id: ast::NodeId::DUMMY,
                                kind: ExprKind::Ident(name.clone()),
                                span: name.span,
                            };
                            self.check_expr(&ident_expr, None)
                        }
                    };
                    let unwrapped = self.unwrap_optional_ty(&hv.ty, *span);
                    let final_ty = if let Some(te) = ty {
                        let (a, _) = resolve_type_expr(
                            self.ctx,
                            self.module_id,
                            te,
                            &self.tp_scope,
                            &self.tp_bounds,
                            self.self_ty.as_ref(),
                            self.in_trait,
                            self.bag,
                        );
                        self.check_assignable(&a, &unwrapped, *span, "`if let` binding");
                        a
                    } else {
                        unwrapped
                    };
                    let loc = self.alloc_local(
                        name.name.clone(),
                        final_ty,
                        false,
                        false,
                        false,
                        false,
                        false,
                        false,
                        name.span,
                    );
                    self.bind_local(&name.name, loc);
                    out.push(HirCondition::Let {
                        local: loc,
                        value: hv,
                    });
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
                    .with_primary_label(span, "expected an optional type"),
                );
                Ty::Error
            }
        }
    }

    /// Checks assignment destination mutability (`let` deep value-path immutability,
    /// struct `self` immutability outside `init`, computed properties read-only,
    /// dictionary subscript `V` vs `V?` write rule).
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
                    Ty::Struct { def, args } => {
                        let sinfo = self.ctx.structs.get(def).cloned();
                        if let Some(s) = sinfo {
                            // Check if computed property -> always read-only!
                            if s.computed_props.iter().any(|cp| cp.name == field.name) {
                                self.bag.emit(
                                    Diagnostic::error(format!(
                                        "cannot assign to read-only computed property `{}.{}`",
                                        s.name, field.name
                                    ))
                                    .with_code("E0338")
                                    .with_primary_label(
                                        field.span,
                                        "computed properties have no setter",
                                    ),
                                );
                                return (HirAssignTarget::Wildcard, Ty::Error);
                            }
                            if let Some(finfo) = s.fields.iter().find(|f| f.name == field.name) {
                                // Check field visibility
                                if s.module_id != self.module_id && !finfo.vis.is_pub() {
                                    self.bag.emit(
                                        Diagnostic::error(format!(
                                            "field `{}` of `{}` is private",
                                            finfo.name, s.name
                                        ))
                                        .with_code("E0339")
                                        .with_primary_label(field.span, "private field"),
                                    );
                                }
                                let is_init_self = self.func_kind == FuncKind::Init
                                    && matches!(receiver.kind, ExprKind::SelfVal);
                                if !is_init_self {
                                    // Check struct receiver mutability (`guide/src/structs-and-classes.md`, `guide/src/enums-and-matching.md`)!
                                    if matches!(receiver.kind, ExprKind::SelfVal) {
                                        self.bag.emit(
                                            Diagnostic::error(format!(
                                                "cannot mutate `self.{}`: struct `self` is immutable",
                                                field.name
                                            ))
                                            .with_code("E0340")
                                            .with_primary_label(
                                                expr.span,
                                                "return a replacement using `self.copy(...)` instead",
                                            ),
                                        );
                                    } else if !finfo.is_var {
                                        self.bag.emit(
                                            Diagnostic::error(format!(
                                                "cannot assign to immutable `let` field `{}`",
                                                field.name
                                            ))
                                            .with_code("E0340")
                                            .with_primary_label(
                                                field.span,
                                                "field declared with `let`",
                                            ),
                                        );
                                    } else if !self.check_mutable_value_path(&rec_hir) {
                                        self.bag.emit(
                                            Diagnostic::error(format!(
                                                "cannot mutate field `{}` through an immutable value path",
                                                field.name
                                            ))
                                            .with_code("E0340")
                                            .with_primary_label(
                                                expr.span,
                                                "binding or enclosing path is immutable (`let`)",
                                            ),
                                        );
                                    }
                                }
                                let mut subst = HashMap::new();
                                for (gp, a) in s.generics.iter().zip(args.iter()) {
                                    subst.insert(gp.id, a.clone());
                                }
                                let fty = finfo.ty.substitute(&subst, None);
                                return (
                                    HirAssignTarget::Field {
                                        receiver: Box::new(rec_hir),
                                        field_index: finfo.index,
                                        field_name: finfo.name.clone(),
                                        is_class_field: false,
                                        is_weak: false,
                                    },
                                    fty,
                                );
                            }
                        }
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "type `{}` has no field `{}`",
                                self.ctx.display_ty(&rec_ty),
                                field.name
                            ))
                            .with_code("E0341")
                            .with_primary_label(field.span, "unknown field"),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
                    }
                    Ty::Class { def, args } => {
                        let cinfo = self.ctx.classes.get(def).cloned();
                        if let Some(c) = cinfo {
                            if c.computed_props.iter().any(|cp| cp.name == field.name) {
                                self.bag.emit(
                                    Diagnostic::error(format!(
                                        "cannot assign to read-only computed property `{}.{}`",
                                        c.name, field.name
                                    ))
                                    .with_code("E0338")
                                    .with_primary_label(
                                        field.span,
                                        "computed properties have no setter",
                                    ),
                                );
                                return (HirAssignTarget::Wildcard, Ty::Error);
                            }
                            if let Some(finfo) = c.fields.iter().find(|f| f.name == field.name) {
                                if c.is_actor {
                                    self.check_actor_field(&rec_hir, &finfo.name, field.span);
                                }
                                if c.module_id != self.module_id && !finfo.vis.is_pub() {
                                    self.bag.emit(
                                        Diagnostic::error(format!(
                                            "field `{}` of class `{}` is private",
                                            finfo.name, c.name
                                        ))
                                        .with_code("E0339")
                                        .with_primary_label(field.span, "private field"),
                                    );
                                }
                                let is_init_self = self.func_kind == FuncKind::Init
                                    && matches!(receiver.kind, ExprKind::SelfVal);
                                // Class `var` fields CAN be mutated through a `let` binding!
                                // Class `let` fields CANNOT be mutated outside `init`.
                                if !is_init_self && !finfo.is_var {
                                    self.bag.emit(
                                        Diagnostic::error(format!(
                                            "cannot assign to immutable `let` field `{}` on class `{}`",
                                            field.name, c.name
                                        ))
                                        .with_code("E0340")
                                        .with_primary_label(field.span, "field declared with `let`"),
                                    );
                                }
                                let mut subst = HashMap::new();
                                for (gp, a) in c.generics.iter().zip(args.iter()) {
                                    subst.insert(gp.id, a.clone());
                                }
                                let fty = finfo.ty.substitute(&subst, None);
                                return (
                                    HirAssignTarget::Field {
                                        receiver: Box::new(rec_hir),
                                        field_index: finfo.index,
                                        field_name: finfo.name.clone(),
                                        is_class_field: true,
                                        is_weak: finfo.is_weak,
                                    },
                                    fty,
                                );
                            }
                        }
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "class `{}` has no field `{}`",
                                self.ctx.display_ty(&rec_ty),
                                field.name
                            ))
                            .with_code("E0341")
                            .with_primary_label(field.span, "unknown field"),
                        );
                        (HirAssignTarget::Wildcard, Ty::Error)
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
        self.box_existential(value, expected)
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
        if let Some(expected) = ty {
            self.check_assignable(expected, &item.ty, expr.span, context);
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
                        StringPart::Expr(e) => {
                            let he = self.check_expr(e, None);
                            hparts.push(HirStringPart::Expr(Box::new(he)));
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
                self.bag.emit(
                    self.ctx
                        .test_import_error(self.module_id, &ident.name, ident.span)
                        .or_else(|| {
                            self.ctx.test_std_item_error(
                                self.module_id,
                                &ident.name,
                                ident.span,
                                false,
                            )
                        })
                        .unwrap_or_else(|| {
                            Diagnostic::error(format!(
                                "cannot find value `{}` in this scope",
                                ident.name
                            ))
                            .with_code("E0337")
                            .with_primary_label(ident.span, "not found in scope")
                        }),
                );
                HirExpr::error(span)
            }
            ExprKind::ImplicitMember(member) => {
                // Contextual unit enum case (e.g. `.none`, `.absent`, `.nfc`, `.granted`)!
                let Some(exp) = expected.filter(|ty| self.has_hint(ty)) else {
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
                if let Some((enum_def, tag, payload)) = self.resolve_enum_case(exp, &member.name) {
                    self.check_enum_payload_arguments(member, payload.len(), &[], None, span);
                    return HirExpr {
                        kind: HirExprKind::EnumUnit { enum_def, tag },
                        ty: exp.clone(),
                        span,
                    };
                }
                self.bag.emit(
                    Diagnostic::error(format!(
                        "type `{}` has no member `.{}`",
                        self.ctx.display_ty(exp),
                        member.name
                    ))
                    .with_code("E0352")
                    .with_primary_label(span, "unknown enum case"),
                );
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
                let mut hthen = self.check_block(then_branch, expected);
                self.scopes.pop();
                let else_expected =
                    expected.or_else(|| (!hthen.ty.is_never()).then_some(&hthen.ty));
                let mut helse = else_branch
                    .as_ref()
                    .map(|eb| Box::new(self.check_value(eb, else_expected)));
                let ty = match &mut helse {
                    Some(eb) => {
                        if !hthen.ty.is_error()
                            && !eb.ty.is_error()
                            && !hthen.ty.is_never()
                            && !eb.ty.is_never()
                        {
                            results::complete_block(self.ctx, &mut hthen, &eb.ty);
                            results::complete_expr(self.ctx, eb, &hthen.ty);
                            self.check_assignable(&hthen.ty, &eb.ty, eb.span, "`else` branch");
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
                for arm in arms {
                    self.scopes.push(HashMap::new());
                    let hpat = self.check_pattern(&arm.pattern, &hsubj.ty, false);
                    let hguard = arm.guard.as_ref().map(|g| {
                        let hg = self.check_expr(g, Some(&Ty::Bool));
                        self.check_assignable(&Ty::Bool, &hg.ty, g.span, "match guard");
                        hg
                    });
                    let hbody = if let ExprKind::Closure {
                        params,
                        ret_ty: None,
                        body,
                    } = &arm.body.kind
                        && params.is_empty()
                        && !matches!(arm_ty, Some(Ty::Fn { .. }))
                    {
                        let hb = self.check_block(body, arm_ty.as_ref());
                        let ty = hb.ty.clone();
                        HirExpr {
                            kind: HirExprKind::Block(hb),
                            ty,
                            span: arm.body.span,
                        }
                    } else {
                        self.check_value(&arm.body, arm_ty.as_ref())
                    };
                    self.scopes.pop();
                    if let Some(at) = &mut arm_ty {
                        self.check_assignable(at, &hbody.ty, arm.body.span, "match arm");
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
            ExprKind::Expect { expr, source_text } => {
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
            let right = self.check_expr(rhs, Some(&left.ty));
            (left, right)
        };
        if !left.ty.is_error() && !right.ty.is_error() {
            self.check_assignable(&left.ty, &right.ty, rhs.span, "comparison operand");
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
        let hl = self.check_expr(lhs, expected);
        let hr = self.check_expr(rhs, Some(&hl.ty));
        let ty = if hl.ty.is_error() || hr.ty.is_error() {
            Ty::Error
        } else if hl.ty == hr.ty && supports_arithmetic(op, &hl.ty) {
            hl.ty.clone()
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
        } else {
            self.bag.emit(
                Diagnostic::error(format!(
                    "mismatched or unsupported operand types `{}` and `{}` for binary operator",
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

    /// Resolve both local and module-qualified unit cases through the same
    /// path, including an explicit type application or a specialized alias.
    fn enum_unit_reference(
        &mut self,
        receiver: &Expr,
        field: &ast::Ident,
        span: Span,
    ) -> Option<HirExpr> {
        let (base, type_args) = match &receiver.kind {
            ExprKind::TypeApply { target, type_args } => (target.as_ref(), type_args.as_slice()),
            _ => (receiver, &[][..]),
        };
        let (requested, visible) = match &base.kind {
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
        let case = self
            .ctx
            .enums
            .get(&def)?
            .cases
            .iter()
            .find(|c| c.name == field.name)?;
        let tag = case.tag;
        let payload_len = case.payload.len();
        if !visible {
            self.bag.emit(
                Diagnostic::error(format!(
                    "type `{}` is private",
                    self.ctx.def_name(requested)
                ))
                .with_code("E0216")
                .with_primary_label(base.span, "private type"),
            );
            return Some(HirExpr::error(span));
        }
        self.check_enum_payload_arguments(field, payload_len, &[], None, span);
        let args = type_args
            .iter()
            .map(|te| {
                resolve_type_expr(
                    self.ctx,
                    self.module_id,
                    te,
                    &self.tp_scope,
                    &self.tp_bounds,
                    self.self_ty.as_ref(),
                    self.in_trait,
                    self.bag,
                )
                .0
            })
            .collect::<Vec<_>>();
        let ty = self
            .call_alias_target(requested, &args, span)
            .unwrap_or(Ty::Enum { def, args });
        if ty.is_error() {
            return Some(HirExpr::error(span));
        }
        if let Ty::Enum { args, .. } = &ty {
            let params = self.ctx.nominal_generics(def).to_vec();
            if !self.check_explicit_type_arg_arity(
                &self.ctx.def_name(def),
                params.len(),
                args.len(),
                span,
            ) {
                return Some(HirExpr::error(span));
            }
            self.check_generic_param_bounds(&self.ctx.def_name(def), &params, args, span);
        }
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
        if self.lookup_local(&name.name).is_some() || self.tp_scope.contains_key(&name.name) {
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
        if let Some(case) = self.enum_unit_reference(receiver, field, span) {
            return case;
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
                    .with_primary_label(span, "expected `Result`"),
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
                resolve_type_expr(
                    self.ctx,
                    self.module_id,
                    te,
                    &self.tp_scope,
                    &self.tp_bounds,
                    self.self_ty.as_ref(),
                    self.in_trait,
                    self.bag,
                )
                .0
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
            let loc = self.alloc_local(
                cp.name.name.clone(),
                pty.clone(),
                false,
                true,
                false,
                false,
                false,
                false,
                cp.span,
            );
            self.bind_local(&cp.name.name, loc);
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

        let explicit_ret = ret_ty_ast.map(|te| {
            resolve_type_expr(
                self.ctx,
                self.module_id,
                te,
                &self.tp_scope,
                &self.tp_bounds,
                self.self_ty.as_ref(),
                self.in_trait,
                self.bag,
            )
            .0
        });
        let (hbody, inferred_ret) = self.check_closure_body(body, explicit_ret, exp_ret);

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
            let mut cands = Vec::new();
            if let Some(defs) = self
                .ctx
                .modules
                .get(&self.module_id)
                .and_then(|m| m.funcs_by_base.get(&name.name))
            {
                cands.extend(defs.iter().copied());
            }
            if let Some(defs) = self
                .ctx
                .modules
                .get(&ModuleId::PRELUDE)
                .and_then(|m| m.funcs_by_base.get(&name.name))
            {
                cands.extend(defs.iter().copied());
            }
            if let Some(imports) = self
                .ctx
                .modules
                .get(&self.module_id)
                .map(|m| m.imports.clone())
            {
                for imp_mid in imports {
                    if imp_mid == self.module_id || imp_mid == ModuleId::PRELUDE {
                        continue;
                    }
                    if let Some(imp_scope) = self.ctx.modules.get(&imp_mid)
                        && imp_scope.package_id == PackageId::STD
                        && let Some(defs) = imp_scope.funcs_by_base.get(&name.name)
                    {
                        for &d in defs {
                            if self.ctx.funcs.get(&d).is_some_and(|f| f.vis.is_pub())
                                && !cands.contains(&d)
                            {
                                cands.push(d);
                            }
                        }
                    }
                }
            }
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
                value.kind = HirExprKind::Move { local, marker };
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
        self.box_existential(value, expected)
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
        let arg_spans: Vec<Span> = args.iter().map(|a| a.span).collect();
        let explicit_type_args: Vec<Ty> = type_args_ast
            .iter()
            .map(|te| {
                resolve_type_expr(
                    self.ctx,
                    self.module_id,
                    te,
                    &self.tp_scope,
                    &self.tp_bounds,
                    self.self_ty.as_ref(),
                    self.in_trait,
                    self.bag,
                )
                .0
            })
            .collect();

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
                &arg_spans,
                expected,
                span,
            );
        }

        // Case C: Member / qualified / static call `lhs.name(args)`!
        if let ExprKind::FieldAccess { receiver, field } = &callee.kind {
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
                    if target_mid != self.module_id && !self.ctx.defs[&tdef].vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "type `{}.{}` is private",
                                mod_ident.name, field.name
                            ))
                            .with_code("E0216")
                            .with_primary_label(field.span, "private type"),
                        );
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
            if let ExprKind::FieldAccess {
                receiver: mod_rec,
                field: ty_ident,
            } = &receiver.kind
                && let ExprKind::Ident(mod_ident) = &mod_rec.kind
                && self.lookup_local(&mod_ident.name).is_none()
                && let Some(target_mid) = self.imported_module(mod_ident)
                && let Some(&tdef) = self
                    .ctx
                    .modules
                    .get(&target_mid)
                    .and_then(|m| m.types.get(&ty_ident.name))
            {
                if target_mid != self.module_id && !self.ctx.defs[&tdef].vis.is_pub() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "type `{}.{}` is private",
                            mod_ident.name, ty_ident.name
                        ))
                        .with_code("E0216")
                        .with_primary_label(ty_ident.span, "private type"),
                    );
                    return HirExpr::error(span);
                }
                return self.check_static_or_enum_call(
                    tdef,
                    &[],
                    field,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    expected,
                    span,
                );
            }
            if let ExprKind::TypeApply { target, type_args } = &receiver.kind
                && let ExprKind::FieldAccess {
                    receiver: mod_rec,
                    field: ty_ident,
                } = &target.kind
                && let ExprKind::Ident(mod_ident) = &mod_rec.kind
                && self.lookup_local(&mod_ident.name).is_none()
                && let Some(target_mid) = self.imported_module(mod_ident)
                && let Some(&tdef) = self
                    .ctx
                    .modules
                    .get(&target_mid)
                    .and_then(|m| m.types.get(&ty_ident.name))
            {
                if target_mid != self.module_id && !self.ctx.defs[&tdef].vis.is_pub() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "type `{}.{}` is private",
                            mod_ident.name, ty_ident.name
                        ))
                        .with_code("E0216")
                        .with_primary_label(ty_ident.span, "private type"),
                    );
                    return HirExpr::error(span);
                }
                let recv_targs: Vec<Ty> = type_args
                    .iter()
                    .map(|te| {
                        resolve_type_expr(
                            self.ctx,
                            self.module_id,
                            te,
                            &self.tp_scope,
                            &self.tp_bounds,
                            self.self_ty.as_ref(),
                            self.in_trait,
                            self.bag,
                        )
                        .0
                    })
                    .collect();
                return self.check_static_or_enum_call(
                    tdef,
                    &recv_targs,
                    field,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    expected,
                    span,
                );
            }

            // C3. Static method on generic type parameter `T.decode(from: reader)` (`guide/src/traits-and-generics.md#static-trait-methods`)!
            if let ExprKind::Ident(tp_ident) = &receiver.kind
                && self.lookup_local(&tp_ident.name).is_none()
                && let Some(&tp_id) = self.tp_scope.get(&tp_ident.name)
            {
                return self.check_generic_static_trait_call(
                    tp_id,
                    &tp_ident.name,
                    field,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    expected,
                    span,
                );
            }

            // C4a. Built-in static calls on primitive/container types (`Set.from(...)`, `Int.defaultValue()`, `String.decode(from:)`, etc.)
            if let ExprKind::Ident(ty_ident) = &receiver.kind
                && self.lookup_local(&ty_ident.name).is_none()
                && let Some(res) = self.try_builtin_type_static_call(
                    &ty_ident.name,
                    &[],
                    field,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    expected,
                    span,
                )
            {
                return res;
            }
            if let ExprKind::TypeApply { target, type_args } = &receiver.kind
                && let ExprKind::Ident(ty_ident) = &target.kind
                && self.lookup_local(&ty_ident.name).is_none()
                && matches!(
                    ty_ident.name.as_str(),
                    "Set" | "Array" | "Dictionary" | "Map"
                )
            {
                let recv_targs: Vec<Ty> = type_args
                    .iter()
                    .map(|te| {
                        resolve_type_expr(
                            self.ctx,
                            self.module_id,
                            te,
                            &self.tp_scope,
                            &self.tp_bounds,
                            self.self_ty.as_ref(),
                            self.in_trait,
                            self.bag,
                        )
                        .0
                    })
                    .collect();
                if let Some(res) = self.try_builtin_type_static_call(
                    &ty_ident.name,
                    &recv_targs,
                    field,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    expected,
                    span,
                ) {
                    return res;
                }
            }

            // C4. Static method or enum constructor on nominal type `Port.parse(443)`, `Job.pending(buf)`, `File.open(p)`!
            if let ExprKind::Ident(ty_ident) = &receiver.kind
                && self.lookup_local(&ty_ident.name).is_none()
                && let Some(tdef) = self.lookup_type_def_unqualified(ty_ident)
            {
                return self.check_static_or_enum_call(
                    tdef,
                    &[],
                    field,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    expected,
                    span,
                );
            }
            if let ExprKind::TypeApply { target, type_args } = &receiver.kind
                && let ExprKind::Ident(ty_ident) = &target.kind
                && self.lookup_local(&ty_ident.name).is_none()
                && let Some(tdef) = self.lookup_type_def_unqualified(ty_ident)
            {
                let recv_targs: Vec<Ty> = type_args
                    .iter()
                    .map(|te| {
                        resolve_type_expr(
                            self.ctx,
                            self.module_id,
                            te,
                            &self.tp_scope,
                            &self.tp_bounds,
                            self.self_ty.as_ref(),
                            self.in_trait,
                            self.bag,
                        )
                        .0
                    })
                    .collect();
                return self.check_static_or_enum_call(
                    tdef,
                    &recv_targs,
                    field,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    expected,
                    span,
                );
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
                &arg_spans,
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
            let targs: Vec<Ty> = type_args
                .iter()
                .map(|te| {
                    resolve_type_expr(
                        self.ctx,
                        self.module_id,
                        te,
                        &self.tp_scope,
                        &self.tp_bounds,
                        self.self_ty.as_ref(),
                        self.in_trait,
                        self.bag,
                    )
                    .0
                })
                .collect();
            if let ExprKind::FieldAccess {
                receiver: mod_rec,
                field: ty_ident,
            } = &target.kind
                && let ExprKind::Ident(mod_ident) = &mod_rec.kind
                && self.lookup_local(&mod_ident.name).is_none()
                && let Some(target_mid) = self.imported_module(mod_ident)
                && let Some(&tdef) = self
                    .ctx
                    .modules
                    .get(&target_mid)
                    .and_then(|m| m.types.get(&ty_ident.name))
            {
                if target_mid != self.module_id && !self.ctx.defs[&tdef].vis.is_pub() {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "type `{}.{}` is private",
                            mod_ident.name, ty_ident.name
                        ))
                        .with_code("E0216")
                        .with_primary_label(ty_ident.span, "private type"),
                    );
                    return HirExpr::error(span);
                }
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
    fn check_enum_payload_arguments(
        &mut self,
        member: &ast::Ident,
        payload_len: usize,
        labels: &[Option<String>],
        args: Option<&[CallArg]>,
        span: Span,
    ) {
        let Some(args) = args else {
            if payload_len != 0 {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "enum case `.{}` requires {} payload argument(s)",
                        member.name, payload_len
                    ))
                    .with_code("E0351")
                    .with_primary_label(span, "missing payload arguments"),
                );
            }
            return;
        };
        if payload_len != args.len() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "enum case `.{}` expects {} argument(s), found {}",
                    member.name,
                    payload_len,
                    args.len()
                ))
                .with_code("E0351")
                .with_primary_label(span, "wrong number of payload arguments"),
            );
        }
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

    fn check_contextual_enum_call(
        &mut self,
        member: &ast::Ident,
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let Some(exp) = expected.filter(|ty| self.has_hint(ty)) else {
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
            self.check_enum_payload_arguments(
                member,
                case.payload.len(),
                &case.labels,
                Some(args),
                span,
            );
            let subst = info
                .generics
                .iter()
                .zip(types)
                .map(|(g, ty)| (g.id, ty.clone()))
                .collect();
            return self.check_enum_arguments(&info, case, subst, args, span);
        }

        // If `exp` is `Result<Infer, E>` or `Result<T, Infer>`, refine it from payload args!
        let mut resolved_exp = exp.clone();
        if let Some((enum_def, tag, payload_tys)) =
            self.resolve_enum_case(&resolved_exp, &member.name)
        {
            let labels = self
                .ctx
                .enums
                .get(&enum_def)
                .and_then(|info| info.cases.get(tag as usize))
                .map(|case| case.labels.clone())
                .unwrap_or_default();
            self.check_enum_payload_arguments(member, payload_tys.len(), &labels, Some(args), span);
            let mut hargs = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                let p_exp = payload_tys.get(i).filter(|t| self.has_hint(t));
                let ha = self.check_call_arg(a, p_exp);
                if let Some(pt) = payload_tys.get(i) {
                    self.check_assignable(pt, &ha.ty, a.span, "enum payload");
                    if let Some(slot) = results::payload(&mut resolved_exp, tag) {
                        results::refine(slot, &ha.ty);
                    }
                }
                hargs.push(ha);
            }
            return HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::EnumVariant { enum_def, tag },
                    args: hargs,
                },
                ty: resolved_exp,
                span,
            };
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no case `.{}`",
                self.ctx.display_ty(exp),
                member.name
            ))
            .with_code("E0352")
            .with_primary_label(span, "unknown enum case"),
        );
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

        // Built-in opaque runtime handle constructors.
        if let Some(wk) = WellKnown::from_def_id(tdef) {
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
                &args.iter().map(|arg| arg.span).collect::<Vec<_>>(),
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
            return HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::StructInit {
                        struct_def: tdef,
                        type_args: final_targs.clone(),
                        supplied_fields: matched_fields.iter().map(|(_, f)| f.index).collect(),
                    },
                    args: hargs,
                },
                ty: Ty::Struct {
                    def: tdef,
                    args: final_targs,
                },
                span,
            };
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
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::ClassInit {
                            class_def: tdef,
                            type_args: final_targs.clone(),
                            supplied_fields: mapping,
                        },
                        args: hargs,
                    },
                    ty: Ty::Class {
                        def: tdef,
                        args: final_targs,
                    },
                    span,
                };
            }
            emit_label_mismatch(
                self.ctx,
                &c.name,
                arg_labels,
                span,
                &args.iter().map(|arg| arg.span).collect::<Vec<_>>(),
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
                    self.check_assignable(field, &value.ty, arg.span, "field value");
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
            self.check_assignable(&expected, &value.ty, arg.span, "field value");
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
        HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: None,
                target: CallTarget::NumericConversion(mode),
                args: vec![arg],
            },
            ty: if mode == NumericConversion::Exact {
                Ty::optional(target)
            } else {
                target
            },
            span,
        }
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
        HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: None,
                target: CallTarget::direct(constructor.def_id(), generics),
                args: inputs,
            },
            ty,
            span,
        }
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
        HirExpr {
            kind: HirExprKind::Call {
                callee: None,
                receiver: None,
                target: CallTarget::direct(WellKnown::SetCtor.def_id(), vec![elem_ty.clone()]),
                args: vec![],
            },
            ty: Ty::set(elem_ty),
            span,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn try_builtin_type_static_call(
        &mut self,
        type_name: &str,
        recv_targs: &[Ty],
        member: &ast::Ident,
        method_targs: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        arg_spans: &[Span],
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<HirExpr> {
        let builtin_hint = self.concrete_hint(expected);
        // 1. `Set.from(_:)` / `Set<T>.from(_:)`
        if type_name == "Set" && member.name == "from" {
            if args.len() != 1 || arg_labels[0].is_some() {
                self.bag.emit(
                    Diagnostic::error("`Set.from(_:)` expects one unlabeled array argument")
                        .with_code("E0236")
                        .with_primary_label(span, "expected `Set.from(items)`"),
                );
                return Some(HirExpr::error(span));
            }
            let expected_elem = recv_targs.first().cloned().or_else(|| match builtin_hint {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            });
            let exp_arr = expected_elem.as_ref().map(|e| Ty::array(e.clone()));
            let ha = self.check_call_arg(&args[0], exp_arr.as_ref());
            let elem_ty = match &ha.ty {
                Ty::Array(inner) => (**inner).clone(),
                Ty::Error => expected_elem.unwrap_or(Ty::Error),
                other => {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "`Set.from(_:)` expects an array `[T]`, found `{}`",
                            self.ctx.display_ty(other)
                        ))
                        .with_code("E0371")
                        .with_primary_label(arg_spans[0], "expected an array"),
                    );
                    Ty::Error
                }
            };
            return Some(HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::direct(
                        WellKnown::SetFromMethod.def_id(),
                        vec![elem_ty.clone()],
                    ),
                    args: vec![ha],
                },
                ty: Ty::set(elem_ty),
                span,
            });
        }

        // 1b. `Float64.fromBits(_ bits: UInt64) -> Float64`
        if type_name == "Float64" && member.name == "fromBits" {
            if args.len() != 1 || arg_labels[0].is_some() {
                self.bag.emit(
                    Diagnostic::error(
                        "`Float64.fromBits(_:)` expects one unlabeled `UInt64` argument",
                    )
                    .with_code("E0236")
                    .with_primary_label(span, "expected `Float64.fromBits(bits)`"),
                );
                return Some(HirExpr::error(span));
            }
            let u64_ty = Ty::Int(IntKind::UInt64);
            let ha = self.check_call_arg(&args[0], Some(&u64_ty));
            if ha.ty != Ty::Error && ha.ty != u64_ty {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`Float64.fromBits(_:)` expects `UInt64`, found `{}`",
                        self.ctx.display_ty(&ha.ty)
                    ))
                    .with_code("E0371")
                    .with_primary_label(arg_spans[0], "expected `UInt64`"),
                );
            }
            return Some(HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::direct(WellKnown::Float64FromBitsMethod.def_id(), vec![]),
                    args: vec![ha],
                },
                ty: Ty::Float64,
                span,
            });
        }

        if type_name == "String"
            && matches!(
                member.name.as_str(),
                "fromUtf8" | "fromUtf8Lossy" | "fromScalars"
            )
        {
            let (wk, element, ret_ty) = match member.name.as_str() {
                "fromScalars" => (
                    WellKnown::StringFromScalarsMethod,
                    Ty::well_known_opaque(WellKnown::UnicodeScalar, vec![]),
                    Ty::String,
                ),
                "fromUtf8Lossy" => (WellKnown::StringFromUtf8LossyMethod, Ty::u8(), Ty::String),
                _ => (
                    WellKnown::StringFromUtf8Method,
                    Ty::u8(),
                    Ty::optional(Ty::String),
                ),
            };
            let array = Ty::array(element);
            let label_sig = format!("String.{}(_:)", member.name);
            let expected = self.ctx.display_ty(&array);
            if args.len() != 1 || arg_labels[0].is_some() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{label_sig}` expects one unlabeled `{expected}` argument"
                    ))
                    .with_code("E0236")
                    .with_primary_label(span, "provide an array without an argument label"),
                );
                return Some(HirExpr::error(span));
            }
            let ha = self.check_call_arg(&args[0], Some(&array));
            if ha.ty != Ty::Error && ha.ty != array {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{label_sig}` expects `{expected}`, found `{}`",
                        self.ctx.display_ty(&ha.ty)
                    ))
                    .with_code("E0371")
                    .with_primary_label(arg_spans[0], format!("expected `{expected}`")),
                );
            }
            return Some(HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::direct(wk.def_id(), vec![]),
                    args: vec![ha],
                },
                ty: ret_ty,
                span,
            });
        }

        // 2. Resolve primitive / container type for built-in static trait methods (`defaultValue`, `decode`)
        let target_ty = match type_name {
            "Bool" => Ty::Bool,
            "Float64" => Ty::Float64,
            "String" => Ty::String,
            "Array" => {
                let e = recv_targs.first().cloned().or_else(|| match builtin_hint {
                    Some(Ty::Array(inner)) => Some((**inner).clone()),
                    _ => None,
                })?;
                Ty::array(e)
            }
            "Set" => {
                let e = recv_targs.first().cloned().or_else(|| match builtin_hint {
                    Some(Ty::Set(inner)) => Some((**inner).clone()),
                    _ => None,
                })?;
                Ty::set(e)
            }
            "Dictionary" | "Map" => {
                let (k, v) = if recv_targs.len() >= 2 {
                    (recv_targs[0].clone(), recv_targs[1].clone())
                } else if let Some(Ty::Dict(k, v)) = builtin_hint {
                    ((**k).clone(), (**v).clone())
                } else {
                    return None;
                };
                Ty::dict(k, v)
            }
            other => Ty::Int(IntKind::from_name(other)?),
        };

        if member.name == "defaultValue"
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &target_ty,
                WellKnown::DefaultTrait.def_id(),
                &self.where_env,
            )
        {
            return Some(HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::direct(
                        WellKnown::DefaultValueMethod.def_id(),
                        vec![target_ty.clone()],
                    ),
                    args: vec![],
                },
                ty: target_ty,
                span,
            });
        }

        if member.name == "decode"
            && satisfies_trait(
                self.ctx,
                &target_ty,
                WellKnown::Decode.def_id(),
                &self.where_env,
            )
        {
            let sig = self.ctx.funcs[&WellKnown::DecodeMethod.def_id()].clone();
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                return Some(self.check_trait_method_call(
                    None,
                    &target_ty,
                    None,
                    WellKnown::Decode.def_id(),
                    WellKnown::DecodeMethod.def_id(),
                    method_targs,
                    args,
                    &mapping,
                    CallContext::Direct(expected),
                    false,
                    span,
                ));
            }
        }

        None
    }

    /// The type arguments to the left of the dot instantiate the nominal
    /// type. An impl may bind them in a different order, nest a parameter,
    /// or require repeated arguments to agree.
    fn bind_static_receiver(
        &mut self,
        def: DefId,
        sig: &FuncSig,
        args: &[Ty],
        span: Span,
    ) -> (Option<Ty>, HashMap<TypeParamId, Ty>) {
        if args.is_empty() {
            return (None, HashMap::new());
        }
        let receiver =
            crate::collect::instantiate_nominal(self.ctx, def, args.to_vec(), span, self.bag);
        // Inside impl<T> Holder<T>, Holder<T>.make(...) explicitly binds
        // T to itself. A general inference pass would skip that binding.
        let subst = sig
            .owner_ty
            .as_ref()
            .and_then(|pattern| crate::traits::match_conformance_head(pattern, &receiver))
            .unwrap_or_default();
        (Some(receiver), subst)
    }

    fn check_explicit_type_arg_arity(
        &mut self,
        type_name: &str,
        expected: usize,
        found: usize,
        span: Span,
    ) -> bool {
        found == 0 || crate::collect::check_type_arity(type_name, expected, found, span, self.bag)
    }

    /// The receiver can determine type arguments introduced by an
    /// inherent impl. Its bounds need checking even when the method
    /// introduces no type parameters of its own.
    fn check_inherent_impl_bounds(
        &mut self,
        sig: &FuncSig,
        subst: &HashMap<TypeParamId, Ty>,
        self_ty: Option<&Ty>,
        span: Span,
    ) {
        let Some(id) = sig.impl_id else { return };
        let Some(owner) = self.ctx.impls.get(&id).filter(|i| i.trait_def.is_none()) else {
            return;
        };
        if let Some(actual) = self_ty
            && !actual.is_error()
            && !actual.contains_infer()
            && crate::traits::match_conformance_head(&owner.target_ty, actual).is_none()
        {
            self.bag.emit(
                Diagnostic::error(format!(
                    "method `{}` requires `{}`, found `{}`",
                    sig.callable_key,
                    self.ctx.display_ty(&owner.target_ty),
                    self.ctx.display_ty(actual)
                ))
                .with_code("E0368")
                .with_primary_label(span, "receiver does not match the impl type"),
            );
            return;
        }
        let bindings = owner
            .generics
            .iter()
            .filter(|gp| !gp.bounds.is_empty())
            .filter_map(|gp| subst.get(&gp.id).map(|ty| (gp, ty)));
        self.ctx
            .check_type_arguments(&sig.name, bindings, &self.where_env, span, self.bag);
    }

    fn check_generic_param_bounds(
        &mut self,
        owner_name: &str,
        generics: &[crate::hir::HirGenericParam],
        targs: &[Ty],
        span: Span,
    ) {
        self.ctx.check_type_arguments(
            owner_name,
            generics.iter().zip(targs),
            &self.where_env,
            span,
            self.bag,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn check_static_or_enum_call(
        &mut self,
        tdef: DefId,
        recv_targs: &[Ty],
        member: &ast::Ident,
        method_targs: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        arg_spans: &[Span],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let expanded = self.call_alias_target(tdef, recv_targs, span);
        if expanded.as_ref().is_some_and(Ty::is_error) {
            return HirExpr::error(span);
        }
        let owner = expanded.and_then(Self::nominal_parts);
        let (tdef, recv_targs) = owner
            .as_ref()
            .map_or((tdef, recv_targs), |(def, args)| (*def, args.as_slice()));
        // 1. Enum variant constructor (`Job.pending(buf)`, `ConfigError.input(e)`, `Result<Int, Never>.ok(42)`)
        if let Some(einfo) = self.ctx.enums.get(&tdef).cloned()
            && let Some(c) = einfo.cases.iter().find(|c| c.name == member.name)
        {
            self.check_enum_payload_arguments(member, c.payload.len(), &c.labels, Some(args), span);
            if !self.check_explicit_type_arg_arity(
                &einfo.name,
                einfo.generics.len(),
                recv_targs.len(),
                span,
            ) || !self.check_explicit_type_arg_arity(&c.name, 0, method_targs.len(), member.span)
            {
                return HirExpr::error(span);
            }
            let mut subst = HashMap::new();
            for (gp, a) in einfo.generics.iter().zip(recv_targs.iter()) {
                subst.insert(gp.id, a.clone());
            }
            // Also seed from expected type if available!
            if let Some(exp) = self.concrete_hint(expected) {
                match exp {
                    Ty::Result { ok, err } if tdef == WellKnown::Result.def_id() => {
                        if let Some(g0) = einfo.generics.first() {
                            subst.entry(g0.id).or_insert_with(|| (**ok).clone());
                        }
                        if let Some(g1) = einfo.generics.get(1) {
                            subst.entry(g1.id).or_insert_with(|| (**err).clone());
                        }
                    }
                    Ty::Optional(inner) if tdef == WellKnown::Optional.def_id() => {
                        if let Some(g0) = einfo.generics.first() {
                            subst.entry(g0.id).or_insert_with(|| (**inner).clone());
                        }
                    }
                    Ty::Enum { def, args: eargs } if *def == tdef => {
                        for (gp, a) in einfo.generics.iter().zip(eargs.iter()) {
                            subst.entry(gp.id).or_insert_with(|| a.clone());
                        }
                    }
                    _ => {}
                }
            }
            return self.check_enum_arguments(&einfo, c, subst, args, span);
        }

        // 2. Static inherent method (`Port.parse(443)`, `Interval.create(low: 9, high: 2)`)
        if let Some(methods) = self.ctx.inherent_methods.get(&tdef).cloned() {
            let static_cands: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == member.name)
                .collect();
            for &mdef in &static_cands {
                let sig = self.ctx.funcs[&mdef].clone();
                if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "static method `{}.{}` is private",
                                self.ctx.def_name(tdef),
                                sig.callable_key
                            ))
                            .with_code("E0234")
                            .with_primary_label(span, "private static method"),
                        );
                        return HirExpr::error(span);
                    }
                    let nominal = self.ctx.nominal_generics(tdef);
                    if !self.check_explicit_type_arg_arity(
                        &self.ctx.def_name(tdef),
                        nominal.len(),
                        recv_targs.len(),
                        span,
                    ) {
                        return HirExpr::error(span);
                    }
                    let (receiver, subst) = self.bind_static_receiver(tdef, &sig, recv_targs, span);
                    let target = if sig.is_external_ffi {
                        CallTarget::ExternalFfi {
                            module_id: sig.module_id,
                            c_symbol: sig.ffi_c_symbol.clone().unwrap_or_default(),
                            is_blocking: sig.ffi_is_blocking,
                        }
                    } else {
                        CallTarget::direct(mdef, vec![])
                    };
                    return self.check_call_with_sig(
                        sig,
                        None,
                        receiver.as_ref(),
                        target,
                        subst,
                        method_targs,
                        args,
                        &mapping,
                        CallContext::Direct(expected),
                        span,
                    );
                }
            }
            if !static_cands.is_empty() {
                emit_label_mismatch(
                    self.ctx,
                    &member.name,
                    arg_labels,
                    span,
                    arg_spans,
                    &static_cands,
                    self.bag,
                );
                return HirExpr::error(span);
            }
        }

        // 3. Reject static call on a trait name directly (e.g. `Decode.decode(from:)` without `T: Decode`)
        if self.ctx.traits.contains_key(&tdef) {
            self.bag.emit(
                Diagnostic::error(format!(
                    "cannot call static trait method `{}` directly on trait `{}`",
                    member.name,
                    self.ctx.def_name(tdef)
                ))
                .with_code("E0277")
                .with_primary_label(span, "call static trait methods through a concrete type or generic parameter `<T: Trait>`"),
            );
            return HirExpr::error(span);
        }

        // 4. Static trait method on concrete type (`Port.decode(from: reader)`)
        let target_ty = crate::collect::instantiate_nominal(
            self.ctx,
            tdef,
            recv_targs.to_vec(),
            span,
            self.bag,
        );
        if let Some(expr) = self.try_static_trait_call(
            &target_ty,
            member,
            method_targs,
            args,
            arg_labels,
            expected,
            span,
        ) {
            return expr;
        }

        // 4b. Built-in static trait methods on concrete nominal types (e.g. `Optional<Int>.defaultValue()`, `Optional<Int>.decode(from:)`)
        if !target_ty.is_error()
            && member.name == "defaultValue"
            && arg_labels.is_empty()
            && satisfies_trait(
                self.ctx,
                &target_ty,
                WellKnown::DefaultTrait.def_id(),
                &self.where_env,
            )
        {
            return HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::direct(
                        WellKnown::DefaultValueMethod.def_id(),
                        vec![target_ty.clone()],
                    ),
                    args: vec![],
                },
                ty: target_ty,
                span,
            };
        }
        if !target_ty.is_error()
            && member.name == "decode"
            && satisfies_trait(
                self.ctx,
                &target_ty,
                WellKnown::Decode.def_id(),
                &self.where_env,
            )
        {
            let sig = self.ctx.funcs[&WellKnown::DecodeMethod.def_id()].clone();
            if let Some(mapping) = match_call_arguments(&sig, arg_labels, args) {
                return self.check_trait_method_call(
                    None,
                    &target_ty,
                    None,
                    WellKnown::Decode.def_id(),
                    WellKnown::DecodeMethod.def_id(),
                    method_targs,
                    args,
                    &mapping,
                    CallContext::Direct(expected),
                    false,
                    span,
                );
            }
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no static method or case `{}`",
                self.ctx.def_name(tdef),
                member.name
            ))
            .with_code("E0358")
            .with_primary_label(member.span, "not found on type"),
        );
        HirExpr::error(span)
    }

    /// Apply the same visibility, ambiguity and conformance rules to calls
    /// on a value, a named type, and a type parameter.
    fn select_trait_method(
        &mut self,
        receiver: &Ty,
        name: &str,
        labels: &[Option<String>],
        args: &[CallArg],
        is_static: bool,
        span: Span,
    ) -> Result<Option<TraitMethod>, ()> {
        let mut candidates = lookup_trait_method_on_ty(
            self.ctx,
            receiver,
            name,
            labels,
            args,
            &self.where_env,
            is_static,
        );
        if candidates.len() > 1 {
            let visible = |candidate: &TraitMethod| {
                self.ctx
                    .def_module(candidate.trait_def)
                    .is_some_and(|module| {
                        module == self.module_id
                            || self
                                .ctx
                                .modules
                                .get(&self.module_id)
                                .is_some_and(|m| m.imports.contains(&module))
                    })
            };
            if candidates.iter().any(visible) {
                candidates.retain(visible);
            }
        }
        // The import can supply the only matching trait on a prelude
        // receiver. Removing it would make the previously valid call fail.
        if let [selected] = candidates.as_slice() {
            self.ctx
                .note_imported_type(self.module_id, selected.trait_def, span);
        }
        if candidates.len() <= 1 {
            return Ok(candidates.pop());
        }
        let names: Vec<_> = candidates
            .iter()
            .map(|c| self.ctx.def_name(c.trait_def))
            .collect();
        self.bag.emit(
            Diagnostic::error(format!(
                "ambiguous call to trait method `{}` on `{}` (provided by traits: {})",
                CallableKey::new(name, labels.to_vec()),
                self.ctx.display_ty(receiver),
                names.join(", ")
            ))
            .with_code("E0278")
            .with_primary_label(span, "ambiguous trait method call"),
        );
        Err(())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_static_trait_call(
        &mut self,
        receiver: &Ty,
        member: &ast::Ident,
        type_args: &[Ty],
        args: &[CallArg],
        labels: &[Option<String>],
        expected: Option<&Ty>,
        span: Span,
    ) -> Option<HirExpr> {
        match self.select_trait_method(receiver, &member.name, labels, args, true, span) {
            Ok(Some(hit)) => Some(self.check_trait_method_call(
                None,
                receiver,
                hit.conformance,
                hit.trait_def,
                hit.method,
                type_args,
                args,
                &hit.mapping,
                CallContext::Direct(expected),
                false,
                span,
            )),
            Ok(None) => None,
            Err(()) => Some(HirExpr::error(span)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_generic_static_trait_call(
        &mut self,
        tp_id: TypeParamId,
        tp_name: &str,
        member: &ast::Ident,
        method_targs: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        _arg_spans: &[Span],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let self_ty = Ty::Param {
            id: tp_id,
            name: tp_name.to_string(),
        };
        if let Some(expr) = self.try_static_trait_call(
            &self_ty,
            member,
            method_targs,
            args,
            arg_labels,
            expected,
            span,
        ) {
            return expr;
        }
        self.bag.emit(
            Diagnostic::error(format!(
                "type parameter `{tp_name}` has no static trait method `{}`",
                member.name
            ))
            .with_code("E0358")
            .with_primary_label(
                member.span,
                "missing trait bound providing this static method",
            ),
        );
        HirExpr::error(span)
    }

    #[allow(clippy::too_many_arguments)]
    fn check_optional_chain_call(
        &mut self,
        receiver: &Expr,
        method: &ast::Ident,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        arg_spans: &[Span],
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
                arg_spans,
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
        let local = self.alloc_local(
            "_receiver".into(),
            inner.clone(),
            false,
            false,
            false,
            false,
            false,
            false,
            Span::DUMMY,
        );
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
        arg_spans: &[Span],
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
                        arg_spans,
                        span,
                    );
                }
            }
        }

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
            if !(matching_base.is_empty() || method.name == "cursor" && arg_labels.is_empty()) {
                emit_label_mismatch(
                    self.ctx,
                    &method.name,
                    arg_labels,
                    span,
                    arg_spans,
                    &matching_base,
                    self.bag,
                );
                return HirExpr::error(span);
            }
        }

        let mut wrong_labels = Vec::new();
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
            wrong_labels = matching_base;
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
                emit_label_mismatch(
                    self.ctx,
                    &method.name,
                    arg_labels,
                    span,
                    arg_spans,
                    &wrong_labels,
                    self.bag,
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

        // 9. Check if receiver has a trait method with wrong labels
        self.bag.emit(
            Diagnostic::error(format!(
                "type `{}` has no method `{}`",
                self.ctx.display_ty(&rec_ty),
                CallableKey::new(&method.name, arg_labels.to_vec())
            ))
            .with_code("E0358")
            .with_primary_label(method.span, "method not found"),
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
        arg_spans: &[Span],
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

        let mut subst = HashMap::new();
        for (gp, a) in s.generics.iter().zip(st_args.iter()) {
            subst.insert(gp.id, a.clone());
        }

        let mut supplied_fields = Vec::with_capacity(args.len());
        let mut hargs = Vec::with_capacity(args.len());
        let mut last_idx: Option<usize> = None;

        for (i, (arg, lbl)) in args.iter().zip(arg_labels.iter()).enumerate() {
            let Some(lname) = lbl else {
                self.bag.emit(
                    Diagnostic::error("`copy` requires labeled field arguments")
                        .with_code("E0236")
                        .with_primary_label(arg_spans[i], "missing field label"),
                );
                return HirExpr::error(span);
            };
            let Some(finfo) = s.fields.iter().find(|f| f.name == *lname) else {
                self.bag.emit(
                    Diagnostic::error(format!("struct `{}` has no stored field `{lname}`", s.name))
                        .with_code("E0341")
                        .with_primary_label(arg_spans[i], "unknown field label in `copy`"),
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
                        arg_spans[i],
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
                            .with_primary_label(arg_spans[i], "repeated field label"),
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
                            arg_spans[i],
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
            self.check_assignable(&fty, &ha.ty, arg.span, "copy field argument");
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
                subst.extend(
                    self.ctx
                        .nominal_generics(*def)
                        .iter()
                        .zip(args)
                        .map(|(p, a)| (p.id, a.clone())),
                );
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
            // Inference has seen all arguments. A diagnosed argument such as
            // `print(pair.99)` cannot determine T. Keep the original error
            // without blaming the caller for omitting a type annotation.
            if ha.ty.is_error()
                && let Ty::Param { id, .. } = raw_pty
                && self.bag.diagnostics().iter().any(|d| {
                    d.is_error() && d.primary_span().is_some_and(|s| ha.span.contains_span(s))
                })
            {
                subst.entry(*id).or_insert(Ty::Error);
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
                    self.check_assignable(&expected_elem, &ha.ty, args[ai].span, "argument");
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
                if WellKnown::from_def_id(*def_id).is_none());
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
                    } else if let Some(dexpr) = &p.default_expr {
                        self.check_value(dexpr, Some(&pty))
                    } else {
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
                        self.bag.emit(
                            Diagnostic::error(format!(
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
                            ),
                        );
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
                        self.check_assignable(pt, &ha.ty, a.span, "argument");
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
            Ty::Error => HirExpr::error(span),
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
        matches!(actual, Ty::Param { id, .. } if *id == parameter && !self.tp_bounds.contains_key(id))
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
            (Ty::Optional(p), Ty::Optional(a))
            | (Ty::Array(p), Ty::Array(a))
            | (Ty::Set(p), Ty::Set(a)) => self.unify_into_subst(p, a, subst),
            (Ty::Dict(pk, pv), Ty::Dict(ak, av)) => {
                self.unify_into_subst(pk, ak, subst);
                self.unify_into_subst(pv, av, subst);
            }
            (Ty::Result { ok: po, err: pe }, Ty::Result { ok: ao, err: ae }) => {
                self.unify_into_subst(po, ao, subst);
                self.unify_into_subst(pe, ae, subst);
            }
            (Ty::Tuple(pf), Ty::Tuple(af)) if pf.len() == af.len() => {
                for (x, y) in pf.iter().zip(af.iter()) {
                    self.unify_into_subst(&x.ty, &y.ty, subst);
                }
            }
            (
                Ty::Fn {
                    params: pp,
                    ret: pr,
                    ..
                },
                Ty::Fn {
                    params: ap,
                    ret: ar,
                    ..
                },
            ) if pp.len() == ap.len() => {
                for (x, y) in pp.iter().zip(ap.iter()) {
                    self.unify_into_subst(x, y, subst);
                }
                self.unify_into_subst(pr, ar, subst);
            }
            (Ty::Struct { def: d1, args: a1 }, Ty::Struct { def: d2, args: a2 })
            | (Ty::Class { def: d1, args: a1 }, Ty::Class { def: d2, args: a2 })
            | (Ty::Enum { def: d1, args: a1 }, Ty::Enum { def: d2, args: a2 })
            | (Ty::Opaque { def: d1, args: a1 }, Ty::Opaque { def: d2, args: a2 })
                if d1 == d2 && a1.len() == a2.len() =>
            {
                for (x, y) in a1.iter().zip(a2.iter()) {
                    self.unify_into_subst(x, y, subst);
                }
            }
            _ => {}
        }
    }

    fn check_assignable(&mut self, expected: &Ty, actual: &Ty, span: Span, context: &str) {
        let ne = self.where_env.normalize(self.ctx, expected);
        let na = self.where_env.normalize(self.ctx, actual);
        if ne.is_error() || na.is_error() || na.is_never() || matches!(ne, Ty::Infer(_)) {
            return;
        }
        if ne.contains_infer() && ty_matches_with_infer(&ne, &na) {
            return;
        }
        if self.where_env.are_equal(self.ctx, &ne, &na) {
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
        let detail = format!(
            "expected {part}`{}`, found `{}`",
            self.ctx.display_ty(expected),
            self.ctx.display_ty(actual)
        );
        self.bag.emit(
            Diagnostic::error(format!("type mismatch in {context}: {detail}"))
                .with_code("E0371")
                .with_primary_label(span, detail),
        );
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
        (Ty::Optional(a), Ty::Optional(b))
        | (Ty::Array(a), Ty::Array(b))
        | (Ty::Set(a), Ty::Set(b)) => ty_matches_with_infer(a, b),
        (Ty::Dict(k1, v1), Ty::Dict(k2, v2)) => {
            ty_matches_with_infer(k1, k2) && ty_matches_with_infer(v1, v2)
        }
        (Ty::Result { ok: o1, err: e1 }, Ty::Result { ok: o2, err: e2 }) => {
            ty_matches_with_infer(o1, o2) && ty_matches_with_infer(e1, e2)
        }
        (Ty::Tuple(f1), Ty::Tuple(f2)) => {
            f1.len() == f2.len()
                && f1
                    .iter()
                    .zip(f2.iter())
                    .all(|(a, b)| ty_matches_with_infer(&a.ty, &b.ty))
        }
        (Ty::Struct { def: d1, args: a1 }, Ty::Struct { def: d2, args: a2 })
        | (Ty::Class { def: d1, args: a1 }, Ty::Class { def: d2, args: a2 })
        | (Ty::Enum { def: d1, args: a1 }, Ty::Enum { def: d2, args: a2 })
        | (Ty::Opaque { def: d1, args: a1 }, Ty::Opaque { def: d2, args: a2 }) => {
            d1 == d2
                && a1.len() == a2.len()
                && a1
                    .iter()
                    .zip(a2.iter())
                    .all(|(x, y)| ty_matches_with_infer(x, y))
        }
        (
            Ty::Fn {
                params: p1,
                ret: r1,
                ..
            },
            Ty::Fn {
                params: p2,
                ret: r2,
                ..
            },
        ) => {
            p1.len() == p2.len()
                && p1
                    .iter()
                    .zip(p2.iter())
                    .all(|(x, y)| ty_matches_with_infer(x, y))
                && ty_matches_with_infer(r1, r2)
        }
        _ => expected == actual,
    }
}
