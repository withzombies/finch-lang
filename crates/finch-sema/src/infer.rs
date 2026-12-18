//! Bidirectional type inference, constant expression evaluator, expression/statement
//! checking, and HIR construction (`guide/src/basics.md`, `guide/src/enums-and-matching.md`, `guide/src/error-handling.md`,
//! `guide/src/structs-and-classes.md`, `guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::{
    self, AssignOp, AssignTarget, BinaryOp, Block, CallArg, Expr, ExprKind, IfCondition,
    OptionalMember, PatLiteral, Pattern, PatternKind, SelectorLabel, Stmt, StmtKind, StringPart,
    UnaryOp,
};

use crate::assoc::WhereEnv;
use crate::collect::{FuncSig, SemaContext, resolve_type_expr};
use crate::definite_init::check_function_definite_init;
use crate::exhaustiveness::check_match_exhaustiveness;
use crate::hir::{
    CallTarget, CaptureMode, ConstValue, FuncKind, HirAssignTarget, HirBlock, HirClass,
    HirClosureCapture, HirComputedProp, HirCondition, HirEnum, HirEnumCase, HirExpr, HirExprKind,
    HirField, HirFunction, HirImpl, HirLocal, HirMatchArm, HirModule, HirModuleLet, HirParam,
    HirPatLiteral, HirPattern, HirPatternKind, HirStmt, HirStmtKind, HirStringPart, HirStruct,
    HirTrait, HirTypeAlias, SynthesizedStructOps,
};
use crate::ids::{
    CallableKey, ClosureId, DefId, LocalId, ModuleId, PackageId, TypeParamId, WellKnown,
};
use crate::resolve::{
    FreeCallResolution, emit_label_mismatch, match_call_labels, resolve_qualified_call,
    resolve_selector_in_list, resolve_unqualified_call,
};
use crate::traits::{
    builtin_iterable_item, check_existential_object_safety, find_conformance, lookup_assoc_binding,
    lookup_trait_method_on_ty, match_conformance_head, satisfies_trait,
};
use crate::ty::{IntKind, TupleFieldTy, Ty};

/// Evaluates all constant expressions (module `let` constants, field defaults, parameter defaults)
/// and type-checks every function, method, initializer, and computed property, producing the
/// complete `BTreeMap<ModuleId, HirModule>`.
pub fn check_all_bodies(
    ctx: &mut SemaContext,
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
            module_lets.push(HirModuleLet {
                def_id: ml.def_id,
                module_id: mid,
                name: ml.name,
                vis: ml.vis,
                ty: final_ty,
                const_val: ml.const_val,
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
                args: s
                    .generics
                    .iter()
                    .map(|g| Ty::Param {
                        id: g.id,
                        name: g.name.clone(),
                    })
                    .collect(),
            };
            let fields: Vec<HirField> = s
                .fields
                .iter()
                .map(|f| {
                    let default_expr = f
                        .default_expr
                        .as_ref()
                        .map(|e| check_standalone_expr(ctx, mid, e, Some(&f.ty), bag));
                    HirField {
                        index: f.index,
                        name: f.name.clone(),
                        vis: f.vis,
                        is_var: f.is_var,
                        is_weak: f.is_weak,
                        ty: f.ty.clone(),
                        has_default: f.default_expr.is_some(),
                        default_const: f.default_const.clone(),
                        default_expr,
                        span: f.span,
                    }
                })
                .collect();
            let computed_props: Vec<HirComputedProp> = s
                .computed_props
                .iter()
                .map(|cp| check_computed_prop(ctx, mid, cp, &self_ty, &s.generics, bag))
                .collect();
            structs.push(HirStruct {
                def_id: s.def_id,
                module_id: mid,
                name: s.name,
                vis: s.vis,
                generics: s.generics,
                fields,
                computed_props,
                synthesized_ops: s.synthesized_ops.map(|o| SynthesizedStructOps { ..o }),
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
                args: c
                    .generics
                    .iter()
                    .map(|g| Ty::Param {
                        id: g.id,
                        name: g.name.clone(),
                    })
                    .collect(),
            };
            let fields: Vec<HirField> = c
                .fields
                .iter()
                .map(|f| {
                    let default_expr = f
                        .default_expr
                        .as_ref()
                        .map(|e| check_standalone_expr(ctx, mid, e, Some(&f.ty), bag));
                    HirField {
                        index: f.index,
                        name: f.name.clone(),
                        vis: f.vis,
                        is_var: f.is_var,
                        is_weak: f.is_weak,
                        ty: f.ty.clone(),
                        has_default: f.default_expr.is_some(),
                        default_const: f.default_const.clone(),
                        default_expr,
                        span: f.span,
                    }
                })
                .collect();
            let computed_props: Vec<HirComputedProp> = c
                .computed_props
                .iter()
                .map(|cp| check_computed_prop(ctx, mid, cp, &self_ty, &c.generics, bag))
                .collect();
            classes.push(HirClass {
                def_id: c.def_id,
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
            .map(|e| HirEnum {
                def_id: e.def_id,
                module_id: mid,
                name: e.name.clone(),
                vis: e.vis,
                generics: e.generics.clone(),
                cases: e
                    .cases
                    .iter()
                    .map(|c| HirEnumCase {
                        tag: c.tag,
                        name: c.name.clone(),
                        payload: c.payload.clone(),
                        span: c.span,
                    })
                    .collect(),
                span: e.span,
            })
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
                let hf = check_function_body(ctx, mdef, Some(tid), &t.generics, bag);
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
            .iter()
            .filter(|i| i.module_id == mid)
            .cloned()
            .collect();
        for imp in mod_impls {
            let mut methods = Vec::new();
            for &idef in &imp.inits {
                let hf = check_function_body(ctx, idef, None, &imp.generics, bag);
                methods.push(hf);
            }
            for &mdef in &imp.methods {
                let hf = check_function_body(ctx, mdef, imp.trait_def, &imp.generics, bag);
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
        fn_ids.sort();
        let mut seen_fns = HashSet::new();
        for fdef in fn_ids {
            if fdef.raw() < WellKnown::FIRST_USER_DEF
                || ctx.funcs.get(&fdef).is_some_and(|f| !f.has_body)
            {
                continue;
            }
            if seen_fns.insert(fdef) {
                let hf = check_function_body(ctx, fdef, None, &[], bag);
                functions.push(hf);
            }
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
                package_id: scope.package_id,
                name: scope.name,
                imports: scope.imports,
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
            f.def_id.raw() >= WellKnown::FIRST_USER_DEF && f.kind != FuncKind::SynthesizedCopy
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
                    Ok(cv) => new_consts.push((idx, Some(cv))),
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
    let res = eval_const_expr(
        ctx,
        ml.module_id,
        &ml.ast_init,
        ml.annotated_ty.as_ref(),
        visiting,
        bag,
    )
    .ok();
    visiting.remove(&ml_id);
    if let Some(cv) = &res
        && let Some(slot) = ctx.module_lets.get_mut(&ml_id)
    {
        slot.const_val = Some(cv.clone());
        if slot.ty.is_error() {
            slot.ty = const_val_ty(cv);
        }
    }
    res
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
        ConstValue::ModuleAtomic { .. } => {
            Ty::well_known_opaque(WellKnown::Atomic, vec![Ty::int()])
        }
        ConstValue::ModuleService { state_ty } => {
            Ty::well_known_opaque(WellKnown::Service, vec![state_ty.clone()])
        }
    }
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
        ExprKind::IntLit { value, .. } => {
            let v = *value as i128;
            if !target_int_kind.fits_i128(v) {
                return Err(format!(
                    "integer literal `{value}` overflows `{target_int_kind}`"
                ));
            }
            Ok(ConstValue::Int {
                kind: target_int_kind,
                value: v,
            })
        }
        ExprKind::FloatLit { raw } => {
            let clean = raw.replace('_', "");
            let val: f64 = clean
                .parse()
                .map_err(|_| format!("invalid float literal `{raw}`"))?;
            Ok(ConstValue::FloatBits(val.to_bits()))
        }
        ExprKind::BoolLit(b) => Ok(ConstValue::Bool(*b)),
        ExprKind::StringLit(s) => Ok(ConstValue::String(s.clone())),
        ExprKind::NilLit => Ok(ConstValue::Nil),
        ExprKind::Tuple(elems) => {
            if elems.is_empty() {
                return Ok(ConstValue::Void);
            }
            let mut vals = Vec::with_capacity(elems.len());
            for e in elems {
                vals.push(eval_const_expr(ctx, mid, &e.value, None, visiting, bag)?);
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
            let rv = eval_const_expr(ctx, mid, rhs, expected, visiting, bag)?;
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
            // Permit `.some(const)` in optional defaults (e.g. `let label: String? = .some("guest")`)!
            if let ExprKind::ImplicitMember(m) = &callee.kind
                && m.name == "some"
                && args.len() == 1
            {
                let inner_exp = match expected {
                    Some(Ty::Optional(inner)) => Some(inner.as_ref()),
                    _ => None,
                };
                return eval_const_expr(ctx, mid, &args[0].value, inner_exp, visiting, bag);
            }
            Err(
                "runtime function calls are not allowed in compile-time constant expressions"
                    .to_string(),
            )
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
    /// Stack of lexical scopes: name -> LocalId
    scopes: Vec<HashMap<String, LocalId>>,
    locals: Vec<HirLocal>,
    /// Depth of currently active closure captures (each entry collects captured outer locals)
    closure_capture_frames: Vec<(usize, Vec<HirClosureCapture>)>,
    next_infer: u32,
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
        scopes: vec![HashMap::new()],
        locals: Vec::new(),
        closure_capture_frames: Vec::new(),
        next_infer: 1,
        next_closure: 0,
        in_loop: false,
        bag,
    };
    checker.check_expr(expr, expected)
}

fn check_computed_prop(
    ctx: &mut SemaContext,
    mid: ModuleId,
    cp: &crate::collect::ComputedPropInfo,
    self_ty: &Ty,
    generics: &[crate::hir::HirGenericParam],
    bag: &mut DiagnosticBag,
) -> HirComputedProp {
    let where_env = WhereEnv::build(ctx, generics, &[], cp.span, bag);
    let tp_scope: HashMap<String, TypeParamId> =
        generics.iter().map(|g| (g.name.clone(), g.id)).collect();
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> =
        generics.iter().map(|g| (g.id, g.bounds.clone())).collect();
    let mut checker = FnChecker {
        ctx,
        module_id: mid,
        func_kind: FuncKind::InherentMethod,
        where_env,
        tp_scope,
        tp_bounds,
        self_ty: Some(self_ty.clone()),
        in_trait: None,
        ret_ty: cp.ty.clone(),
        scopes: vec![HashMap::new()],
        locals: Vec::new(),
        closure_capture_frames: Vec::new(),
        next_infer: 1,
        next_closure: 0,
        in_loop: false,
        bag,
    };
    let self_loc = checker.alloc_local(
        "self".to_string(),
        self_ty.clone(),
        false,
        false,
        true,
        false,
        false,
        false,
        cp.span,
    );
    checker.bind_local("self", self_loc);
    let body = checker.check_block(&cp.ast_body, Some(&cp.ty));
    HirComputedProp {
        def_id: cp.def_id,
        name: cp.name.clone(),
        vis: cp.vis,
        ty: cp.ty.clone(),
        body,
        locals: checker.locals,
        span: cp.span,
    }
}

fn check_function_body(
    ctx: &mut SemaContext,
    fdef: DefId,
    in_trait: Option<DefId>,
    outer_generics: &[crate::hir::HirGenericParam],
    bag: &mut DiagnosticBag,
) -> HirFunction {
    let sig = ctx.funcs[&fdef].clone();
    let mut all_generics = outer_generics.to_vec();
    all_generics.extend(sig.generics.clone());

    let mut where_env = WhereEnv::build(ctx, &all_generics, &sig.where_predicates, sig.span, bag);
    if let Some(tdef) = in_trait
        && sig.kind == FuncKind::TraitDefault
    {
        where_env.add_self_trait_bound(ctx, tdef);
    }
    let tp_scope: HashMap<String, TypeParamId> = all_generics
        .iter()
        .map(|g| (g.name.clone(), g.id))
        .collect();
    let tp_bounds: HashMap<TypeParamId, Vec<DefId>> = all_generics
        .iter()
        .map(|g| (g.id, g.bounds.clone()))
        .collect();

    let mut checker = FnChecker {
        ctx,
        module_id: sig.module_id,
        func_kind: sig.kind,
        where_env,
        tp_scope,
        tp_bounds,
        self_ty: sig.owner_ty.clone(),
        in_trait,
        ret_ty: if sig.kind == FuncKind::Init {
            Ty::Void
        } else {
            sig.ret_ty.clone()
        },
        scopes: vec![HashMap::new()],
        locals: Vec::new(),
        closure_capture_frames: Vec::new(),
        next_infer: 1,
        next_closure: 0,
        in_loop: false,
        bag,
    };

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
            is_variadic: p.is_variadic,
            has_default: p.default_expr.is_some() || p.default_const.is_some(),
            default_const: p.default_const.clone(),
            span: p.span,
        });
    }

    // Check body if present.
    let body = sig.ast_body.as_ref().map(|blk| {
        let expected_ret = if sig.kind == FuncKind::Init || sig.ret_ty == Ty::Void {
            None
        } else {
            Some(sig.ret_ty.clone())
        };
        let checked = checker.check_block(blk, expected_ret.as_ref());
        // If single-expression implicit return, verify type matches `ret_ty`!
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

    // Run definite initialization, `let` immutability, `guard` divergence, and missing return checks!
    check_function_definite_init(ctx, &hf, bag);
    hf
}

impl<'a> FnChecker<'a> {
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
        let single = blk.single_expr().is_some();

        for (idx, stmt) in blk.stmts.iter().enumerate() {
            let is_last = idx + 1 == blk.stmts.len();
            if is_last
                && single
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
                let e = self.check_expr(expr, expected);
                tail_expr = Some(Box::new(e));
                break;
            }
            if let Some(hs) = self.check_stmt(stmt) {
                stmts.push(hs);
            }
        }

        self.scopes.pop();
        let ty = tail_expr.as_ref().map(|e| e.ty.clone()).unwrap_or(Ty::Void);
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
                    let enclosing_err = match &self.ret_ty {
                        Ty::Result { err, .. } => (**err).clone(),
                        _ => Ty::Error,
                    };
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

                let hir_init = self.check_expr(init, expected_init.as_ref());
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
                let expected_val = if target_ty.is_error() {
                    None
                } else {
                    Some(&target_ty)
                };
                let hir_val = self.check_expr(value, expected_val);
                if !target_ty.is_error() && !hir_val.ty.is_error() {
                    if *op != AssignOp::Assign && !target_ty.is_int() && target_ty != Ty::Float64 {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "compound assignment requires a numeric type, found `{}`",
                                self.ctx.display_ty(&target_ty)
                            ))
                            .with_code("E0331")
                            .with_primary_label(stmt.span, "invalid compound assignment target"),
                        );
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
                    }
                    _ => {}
                }
                HirStmtKind::Return(hir_expr)
            }
            StmtKind::Guard {
                conditions,
                else_body,
            } => {
                // In `guard let x else { ... }`, the `else` block sees the ORIGINAL outer `x`,
                // while code AFTER `guard` sees the shadowed unwrapped `x` (`guide/src/enums-and-matching.md`)!
                let mut hir_conds = Vec::new();
                let mut post_bindings: Vec<(String, LocalId)> = Vec::new();

                for cond in conditions {
                    match cond {
                        IfCondition::Expr(e) => {
                            let he = self.check_expr(e, Some(&Ty::Bool));
                            self.check_assignable(&Ty::Bool, &he.ty, e.span, "`guard` condition");
                            hir_conds.push(HirCondition::Expr(he));
                        }
                        IfCondition::Let {
                            name,
                            ty,
                            value,
                            span,
                        } => {
                            let val_hir = match value {
                                Some(v) => self.check_expr(v, None),
                                None => {
                                    // Shorthand `guard let score else`: reads existing `score: T?`
                                    let ident_expr = Expr {
                                        id: ast::NodeId::DUMMY,
                                        kind: ExprKind::Ident(name.clone()),
                                        span: name.span,
                                    };
                                    self.check_expr(&ident_expr, None)
                                }
                            };
                            let unwrapped = self.unwrap_optional_ty(&val_hir.ty, *span);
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
                                self.check_assignable(&a, &unwrapped, *span, "`guard let` binding");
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
                            post_bindings.push((name.name.clone(), loc));
                            hir_conds.push(HirCondition::Let {
                                local: loc,
                                value: val_hir,
                            });
                        }
                        IfCondition::Case { pattern, value, .. } => {
                            let hv = self.check_expr(value, None);
                            let hp = self.check_pattern(pattern, &hv.ty, false);
                            hir_conds.push(HirCondition::Case {
                                pattern: hp,
                                value: hv,
                            });
                        }
                    }
                }

                // Check `else` body BEFORE introducing shadowed bindings!
                let hir_else = self.check_block(else_body, None);

                // Now introduce shadowed bindings into the enclosing scope!
                for (name, loc) in post_bindings {
                    self.bind_local(&name, loc);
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
        if let Some(item) = builtin_iterable_item(&norm) {
            return (None, Ty::Error, item);
        }
        let iterable_def = WellKnown::Iterable.def_id();
        let cursor_def = WellKnown::Cursor.def_id();

        // Generic `S: Iterable`
        if self.where_env.has_bound(self.ctx, &norm, iterable_def) {
            let iter_proj = Ty::AssocProj {
                base: Box::new(norm),
                trait_def: iterable_def,
                assoc_name: "Iter".to_string(),
            };
            let item_proj = Ty::AssocProj {
                base: Box::new(iter_proj.clone()),
                trait_def: cursor_def,
                assoc_name: "Item".to_string(),
            };
            let norm_item = self.where_env.normalize(self.ctx, &item_proj);
            return (None, iter_proj, norm_item);
        }

        // Concrete conformance `impl Iterable for Scores`
        if let Some((conf, subst)) =
            find_conformance(self.ctx, &norm, iterable_def, &self.where_env)
        {
            let conf_id = conf.id;
            let cursor_ty = conf
                .assoc_bindings
                .get("Iter")
                .map(|t| t.substitute(&subst, Some(&norm)))
                .unwrap_or(Ty::Error);
            let item_ty =
                lookup_assoc_binding(self.ctx, &cursor_ty, cursor_def, "Item").unwrap_or(Ty::Error);
            return (Some(conf_id), cursor_ty, item_ty);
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
            AssignTarget::Wildcard(_) => (HirAssignTarget::Wildcard, Ty::Error),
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
                                    } else if !self.is_mutable_value_path(receiver) {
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
                                    // If mutating through a captured local `var`, record mutation on root!
                                    self.record_path_mutation(receiver);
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
                if !self.is_mutable_value_path(receiver) {
                    self.bag.emit(
                        Diagnostic::error("cannot assign through subscript on an immutable value")
                            .with_code("E0340")
                            .with_primary_label(expr.span, "binding is immutable (`let`)"),
                    );
                }
                self.record_path_mutation(receiver);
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

    fn is_mutable_value_path(&self, expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Ident(ident) => {
                if let Some(loc) = self.lookup_local(&ident.name) {
                    let info = &self.locals[loc.index()];
                    info.is_var || matches!(info.ty, Ty::Class { .. })
                } else {
                    false
                }
            }
            ExprKind::SelfVal => {
                self.func_kind == FuncKind::Init || matches!(self.self_ty, Some(Ty::Class { .. }))
            }
            ExprKind::FieldAccess { receiver, field } => {
                // If receiver is a class, mutating a `var` field on it is allowed even via `let`.
                if let Some(rty) = self.peek_expr_nominal_ty(receiver) {
                    if let Ty::Class { def, .. } = rty {
                        return self
                            .ctx
                            .classes
                            .get(&def)
                            .and_then(|c| c.fields.iter().find(|f| f.name == field.name))
                            .is_some_and(|f| f.is_var);
                    }
                    if let Ty::Struct { def, .. } = rty {
                        let field_is_var = self
                            .ctx
                            .structs
                            .get(&def)
                            .and_then(|s| s.fields.iter().find(|f| f.name == field.name))
                            .is_some_and(|f| f.is_var);
                        return field_is_var && self.is_mutable_value_path(receiver);
                    }
                }
                self.is_mutable_value_path(receiver)
            }
            ExprKind::Index { receiver, .. } => self.is_mutable_value_path(receiver),
            ExprKind::Grouped(inner) => self.is_mutable_value_path(inner),
            _ => false,
        }
    }

    fn peek_expr_nominal_ty(&self, expr: &Expr) -> Option<Ty> {
        match &expr.kind {
            ExprKind::Ident(id) => self
                .lookup_local(&id.name)
                .map(|l| self.locals[l.index()].ty.clone()),
            ExprKind::SelfVal => self.self_ty.clone(),
            _ => None,
        }
    }

    fn record_path_mutation(&mut self, expr: &Expr) {
        match &expr.kind {
            ExprKind::Ident(ident) => {
                if let Some(loc) = self.lookup_local(&ident.name) {
                    self.record_capture(loc, true, false, ident.span);
                }
            }
            ExprKind::FieldAccess { receiver, .. }
            | ExprKind::Index { receiver, .. }
            | ExprKind::Grouped(receiver) => self.record_path_mutation(receiver),
            _ => {}
        }
    }

    fn check_pattern(&mut self, pat: &Pattern, expected_ty: &Ty, is_var: bool) -> HirPattern {
        let norm_ty = self.where_env.normalize(self.ctx, expected_ty);
        let kind = match &pat.kind {
            PatternKind::Wildcard => HirPatternKind::Wildcard,
            PatternKind::Binding { name, .. } => {
                let loc = self.alloc_local(
                    name.name.clone(),
                    norm_ty.clone(),
                    is_var,
                    false,
                    false,
                    false,
                    false,
                    false,
                    name.span,
                );
                self.bind_local(&name.name, loc);
                HirPatternKind::Binding(loc)
            }
            PatternKind::Literal(lit) => {
                let (hlit, lit_ty) = match lit {
                    PatLiteral::Int { value, negated, .. } => {
                        let signed = if *negated {
                            -(*value as i128)
                        } else {
                            *value as i128
                        };
                        let k = match norm_ty {
                            Ty::Int(ik) => ik,
                            _ => IntKind::Int,
                        };
                        (HirPatLiteral::Int(signed), Ty::Int(k))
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
                        self.check_pattern(p, elem_tys.get(i).unwrap_or(&Ty::Error), is_var)
                    })
                    .collect();
                HirPatternKind::Tuple(subs)
            }
            PatternKind::EnumCase {
                case_name, args, ..
            } => {
                if let Some((enum_def, tag, payload_tys)) =
                    self.resolve_enum_case(&norm_ty, &case_name.name)
                {
                    if payload_tys.len() != args.len() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "enum case `.{}` expects {} payload argument(s), found {}",
                                case_name.name,
                                payload_tys.len(),
                                args.len()
                            ))
                            .with_code("E0345")
                            .with_primary_label(pat.span, "wrong number of payload patterns"),
                        );
                    }
                    let hargs = args
                        .iter()
                        .enumerate()
                        .map(|(i, a)| {
                            self.check_pattern(a, payload_tys.get(i).unwrap_or(&Ty::Error), is_var)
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
            PatternKind::Or(alts) => {
                let subs = alts
                    .iter()
                    .map(|a| self.check_pattern(a, &norm_ty, is_var))
                    .collect();
                HirPatternKind::Or(subs)
            }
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
                let mut subst = HashMap::new();
                for (gp, arg) in einfo.generics.iter().zip(args.iter()) {
                    subst.insert(gp.id, arg.clone());
                }
                let payload = c
                    .payload
                    .iter()
                    .map(|p| p.substitute(&subst, None))
                    .collect();
                Some((def, c.tag, payload))
            }
            _ => None,
        }
    }

    fn check_expr(&mut self, expr: &Expr, expected: Option<&Ty>) -> HirExpr {
        let span = expr.span;
        match &expr.kind {
            ExprKind::Grouped(inner) => self.check_expr(inner, expected),
            ExprKind::IntLit { value, .. } => {
                let kind = match expected {
                    Some(Ty::Int(k)) => *k,
                    _ => IntKind::Int,
                };
                let val = *value as i128;
                if !kind.fits_i128(val) {
                    self.bag.emit(
                        Diagnostic::error(format!("integer literal `{value}` overflows `{kind}`"))
                            .with_code("E0347")
                            .with_primary_label(span, format!("does not fit in `{kind}`")),
                    );
                }
                HirExpr {
                    kind: HirExprKind::IntLit { value: val, kind },
                    ty: Ty::Int(kind),
                    span,
                }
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
                let ty = match expected {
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
                    HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    }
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
                    let sig = &self.ctx.funcs[&fdef];
                    let fn_ty = Ty::Fn {
                        params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                        ret: Box::new(sig.ret_ty.clone()),
                        param_sending: sig.params.iter().map(|p| p.is_sending).collect(),
                        ret_sending: sig.ret_sending,
                    };
                    return HirExpr {
                        kind: HirExprKind::FuncRef {
                            def_id: fdef,
                            receiver: None,
                            type_args: vec![],
                        },
                        ty: fn_ty,
                        span,
                    };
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
                    let sig = &self.ctx.funcs[&fdef];
                    let fn_ty = Ty::Fn {
                        params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                        ret: Box::new(sig.ret_ty.clone()),
                        param_sending: sig.params.iter().map(|p| p.is_sending).collect(),
                        ret_sending: sig.ret_sending,
                    };
                    return HirExpr {
                        kind: HirExprKind::FuncRef {
                            def_id: fdef,
                            receiver: None,
                            type_args: vec![],
                        },
                        ty: fn_ty,
                        span,
                    };
                }
                self.bag.emit(
                    Diagnostic::error(format!("cannot find value `{}` in this scope", ident.name))
                        .with_code("E0337")
                        .with_primary_label(ident.span, "not found in scope"),
                );
                HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                }
            }
            ExprKind::ImplicitMember(member) => {
                // Contextual unit enum case (e.g. `.none`, `.absent`, `.nfc`, `.granted`)!
                let Some(exp) = expected else {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot infer enum type for `.{}` without contextual type",
                            member.name
                        ))
                        .with_code("E0350")
                        .with_primary_label(span, "add a type annotation or qualify the enum type"),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                };
                if exp.is_error() {
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
                if let Some((enum_def, tag, payload)) = self.resolve_enum_case(exp, &member.name) {
                    if !payload.is_empty() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "enum case `.{}` requires {} payload argument(s)",
                                member.name,
                                payload.len()
                            ))
                            .with_code("E0351")
                            .with_primary_label(span, "missing payload arguments"),
                        );
                    }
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
                HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                }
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
                    let he = self.check_expr(&e.value, exp_i);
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
                let mut elem_ty = exp_elem.filter(|t| !matches!(t, Ty::Infer(_))).cloned();
                for e in elems {
                    let he = self.check_expr(e, elem_ty.as_ref());
                    if let Some(et) = &elem_ty {
                        self.check_assignable(et, &he.ty, e.span, "array element");
                    } else if !he.ty.is_error() {
                        elem_ty = Some(he.ty.clone());
                    }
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
                    let hk = self.check_expr(k, k_ty.as_ref());
                    let hv = self.check_expr(v, v_ty.as_ref());
                    if let Some(kt) = &k_ty {
                        self.check_assignable(kt, &hk.ty, k.span, "dictionary key");
                    } else if !hk.ty.is_error() {
                        k_ty = Some(hk.ty.clone());
                    }
                    if let Some(vt) = &v_ty {
                        self.check_assignable(vt, &hv.ty, v.span, "dictionary value");
                    } else if !hv.ty.is_error() {
                        v_ty = Some(hv.ty.clone());
                    }
                    h_pairs.push((hk, hv));
                }
                HirExpr {
                    kind: HirExprKind::DictLit(h_pairs),
                    ty: Ty::dict(k_ty.unwrap_or(Ty::Error), v_ty.unwrap_or(Ty::Error)),
                    span,
                }
            }
            ExprKind::Unary { op, operand } => {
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
                self.check_field_access(receiver, field, span)
            }
            ExprKind::TupleIndex {
                receiver,
                index,
                index_span,
            } => {
                let rec = self.check_expr(receiver, None);
                let ty = match &rec.ty {
                    Ty::Tuple(fields) => match fields.get(*index as usize) {
                        Some(f) => f.ty.clone(),
                        None => {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "tuple index `.{index}` out of range for tuple of length {}",
                                    fields.len()
                                ))
                                .with_code("E0355")
                                .with_primary_label(*index_span, "out of bounds"),
                            );
                            Ty::Error
                        }
                    },
                    Ty::Error => Ty::Error,
                    other => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "cannot use tuple index `.{index}` on non-tuple type `{}`",
                                self.ctx.display_ty(other)
                            ))
                            .with_code("E0355")
                            .with_primary_label(*index_span, "not a tuple"),
                        );
                        Ty::Error
                    }
                };
                HirExpr {
                    kind: HirExprKind::TupleIndex {
                        receiver: Box::new(rec),
                        index: *index,
                    },
                    ty,
                    span,
                }
            }
            ExprKind::OptionalChain { receiver, member } => {
                self.check_optional_chain(receiver, member, span)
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
                let enclosing_err = match &self.ret_ty {
                    Ty::Result { err, .. } => Some((**err).clone()),
                    _ => None,
                };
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
                let hthen = self.check_block(then_branch, expected);
                self.scopes.pop();
                let helse = else_branch
                    .as_ref()
                    .map(|eb| Box::new(self.check_expr(eb, expected.or(Some(&hthen.ty)))));
                let ty = match &helse {
                    Some(eb) => {
                        if !hthen.ty.is_error()
                            && !eb.ty.is_error()
                            && !hthen.ty.is_never()
                            && !eb.ty.is_never()
                        {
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
                let mut harms = Vec::with_capacity(arms.len());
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
                        self.check_expr(&arm.body, arm_ty.as_ref())
                    };
                    self.scopes.pop();
                    if let Some(at) = &arm_ty {
                        if !hbody.ty.is_never() && !at.is_never() {
                            self.check_assignable(at, &hbody.ty, arm.body.span, "match arm");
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

                // Run Maranget exhaustiveness & reachability checker!
                check_match_exhaustiveness(self.ctx, &hsubj.ty, &harms, span, self.bag);

                let final_ty = arm_ty.unwrap_or_else(|| {
                    if hsubj.ty.is_never() {
                        Ty::Never
                    } else {
                        Ty::Void
                    }
                });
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
                HirExpr {
                    kind: HirExprKind::Expect {
                        expr: Box::new(he),
                        source_text: source_text.clone(),
                    },
                    ty: Ty::Void,
                    span,
                }
            }
            ExprKind::TypeApply { .. }
            | ExprKind::SelfType
            | ExprKind::Wildcard
            | ExprKind::Error => HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            },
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
                let hr = self.check_expr(rhs, Some(&inner));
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
            BinaryOp::Eq | BinaryOp::Ne => {
                let hl = self.check_expr(lhs, None);
                let hr = self.check_expr(rhs, Some(&hl.ty));
                if !hl.ty.is_error() && !hr.ty.is_error() {
                    self.check_assignable(&hl.ty, &hr.ty, rhs.span, "equality comparison");
                }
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
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                let hl = self.check_expr(lhs, None);
                let hr = self.check_expr(rhs, Some(&hl.ty));
                if !hl.ty.is_error() && !hr.ty.is_error() {
                    self.check_assignable(&hl.ty, &hr.ty, rhs.span, "comparison operand");
                }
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
            _ => {}
        }

        // Arithmetic & string concatenation (`+`)
        let hl = self.check_expr(lhs, expected);
        let hr = self.check_expr(rhs, Some(&hl.ty));
        let ty = if hl.ty.is_error() || hr.ty.is_error() {
            Ty::Error
        } else if op == BinaryOp::Add && hl.ty == Ty::String && hr.ty == Ty::String {
            Ty::String
        } else if (hl.ty.is_int() || hl.ty == Ty::Float64) && hl.ty == hr.ty {
            hl.ty.clone()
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

    fn check_field_access(&mut self, receiver: &Expr, field: &ast::Ident, span: Span) -> HirExpr {
        // Check if receiver is a module qualifier (`scores.value`, `math.abs`) or enum qualifier (`Lookup.absent`)!
        if let ExprKind::Ident(ident) = &receiver.kind {
            if self.lookup_local(&ident.name).is_none()
                && let Some(tmid) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.imported_names.get(&ident.name).copied())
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
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                    let fn_ty = Ty::Fn {
                        params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                        ret: Box::new(sig.ret_ty.clone()),
                        param_sending: sig.params.iter().map(|p| p.is_sending).collect(),
                        ret_sending: sig.ret_sending,
                    };
                    return HirExpr {
                        kind: HirExprKind::FuncRef {
                            def_id: fdef,
                            receiver: None,
                            type_args: vec![],
                        },
                        ty: fn_ty,
                        span,
                    };
                }
            }
            // Enum unit case `EnumName.caseName`
            if self.lookup_local(&ident.name).is_none()
                && let Some(tdef) = self.lookup_type_def_unqualified(&ident.name)
                && let Some(einfo) = self.ctx.enums.get(&tdef)
                && let Some(c) = einfo.cases.iter().find(|c| c.name == field.name)
            {
                let ty = Ty::Enum {
                    def: tdef,
                    args: vec![],
                };
                return HirExpr {
                    kind: HirExprKind::EnumUnit {
                        enum_def: tdef,
                        tag: c.tag,
                    },
                    ty,
                    span,
                };
            }
        }

        // Module-qualified enum unit case `mod.EnumName.caseName`
        if let ExprKind::FieldAccess {
            receiver: mod_rec,
            field: ty_ident,
        } = &receiver.kind
            && let ExprKind::Ident(mod_ident) = &mod_rec.kind
            && self.lookup_local(&mod_ident.name).is_none()
            && let Some(tmid) = self
                .ctx
                .modules
                .get(&self.module_id)
                .and_then(|m| m.imported_names.get(&mod_ident.name).copied())
            && let Some(&tdef) = self
                .ctx
                .modules
                .get(&tmid)
                .and_then(|m| m.types.get(&ty_ident.name))
            && let Some(einfo) = self.ctx.enums.get(&tdef)
            && let Some(c) = einfo.cases.iter().find(|c| c.name == field.name)
        {
            if tmid != self.module_id && !self.ctx.defs[&tdef].vis.is_pub() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "type `{}.{}` is private",
                        mod_ident.name, ty_ident.name
                    ))
                    .with_code("E0216")
                    .with_primary_label(ty_ident.span, "private type"),
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            let ty = Ty::Enum {
                def: tdef,
                args: vec![],
            };
            return HirExpr {
                kind: HirExprKind::EnumUnit {
                    enum_def: tdef,
                    tag: c.tag,
                },
                ty,
                span,
            };
        }

        // Generic enum unit case `EnumName<T...>.caseName` or `mod.EnumName<T...>.caseName`
        if let ExprKind::TypeApply { target, type_args } = &receiver.kind {
            let resolved_enum = match &target.kind {
                ExprKind::Ident(ty_ident) if self.lookup_local(&ty_ident.name).is_none() => self
                    .lookup_type_def_unqualified(&ty_ident.name)
                    .map(|d| (d, true)),
                ExprKind::FieldAccess {
                    receiver: mod_rec,
                    field: ty_ident,
                } => {
                    if let ExprKind::Ident(mod_ident) = &mod_rec.kind
                        && self.lookup_local(&mod_ident.name).is_none()
                        && let Some(tmid) = self
                            .ctx
                            .modules
                            .get(&self.module_id)
                            .and_then(|m| m.imported_names.get(&mod_ident.name).copied())
                        && let Some(&tdef) = self
                            .ctx
                            .modules
                            .get(&tmid)
                            .and_then(|m| m.types.get(&ty_ident.name))
                    {
                        let visible = tmid == self.module_id || self.ctx.defs[&tdef].vis.is_pub();
                        Some((tdef, visible))
                    } else {
                        None
                    }
                }
                _ => None,
            };
            if let Some((tdef, visible)) = resolved_enum
                && let Some(einfo) = self.ctx.enums.get(&tdef)
                && let Some(tag) = einfo
                    .cases
                    .iter()
                    .find(|c| c.name == field.name)
                    .map(|c| c.tag)
            {
                if !visible {
                    self.bag.emit(
                        Diagnostic::error(format!("type `{}` is private", self.ctx.def_name(tdef)))
                            .with_code("E0216")
                            .with_primary_label(target.span, "private type"),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
                let args: Vec<Ty> = type_args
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
                let ty = Ty::Enum { def: tdef, args };
                return HirExpr {
                    kind: HirExprKind::EnumUnit {
                        enum_def: tdef,
                        tag,
                    },
                    ty,
                    span,
                };
            }
        }

        let rec = self.check_expr(receiver, None);
        let rec_ty = self.where_env.normalize(self.ctx, &rec.ty);

        // Built-in properties on String, Array, Dict, Set, Utf8View, ScalarView
        match (&rec_ty, field.name.as_str()) {
            (Ty::String, "count") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 0,
                        field_name: "count".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::int(),
                    span,
                };
            }
            (Ty::String, "isEmpty") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 1,
                        field_name: "isEmpty".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            (Ty::String, "utf8") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 2,
                        field_name: "utf8".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::well_known_opaque(WellKnown::Utf8View, vec![]),
                    span,
                };
            }
            (Ty::String, "scalars") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 3,
                        field_name: "scalars".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::well_known_opaque(WellKnown::ScalarView, vec![]),
                    span,
                };
            }
            (Ty::Array(_) | Ty::Dict(_, _) | Ty::Set(_), "count") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 0,
                        field_name: "count".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::int(),
                    span,
                };
            }
            (Ty::Array(_) | Ty::Dict(_, _) | Ty::Set(_), "isEmpty") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 1,
                        field_name: "isEmpty".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            (Ty::Array(elem), "first") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 2,
                        field_name: "first".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::optional((**elem).clone()),
                    span,
                };
            }
            (Ty::Array(elem), "last") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 3,
                        field_name: "last".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::optional((**elem).clone()),
                    span,
                };
            }
            (Ty::Optional(_), "isSome") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 0,
                        field_name: "isSome".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            (Ty::Optional(_), "isNone") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 1,
                        field_name: "isNone".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            (Ty::Result { .. }, "isOk") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 0,
                        field_name: "isOk".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            (Ty::Result { .. }, "isErr") => {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 1,
                        field_name: "isErr".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            (Ty::Opaque { def, .. }, "count")
                if *def == WellKnown::Utf8View.def_id()
                    || *def == WellKnown::ScalarView.def_id() =>
            {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 0,
                        field_name: "count".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::int(),
                    span,
                };
            }
            (Ty::Opaque { def, .. }, "isEmpty")
                if *def == WellKnown::Utf8View.def_id()
                    || *def == WellKnown::ScalarView.def_id() =>
            {
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: 1,
                        field_name: "isEmpty".to_string(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            (Ty::Float64, "isNaN" | "isInfinite" | "isFinite" | "isSignNegative") => {
                let idx = match field.name.as_str() {
                    "isNaN" => 0,
                    "isInfinite" => 1,
                    "isFinite" => 2,
                    _ => 3,
                };
                return HirExpr {
                    kind: HirExprKind::FieldAccess {
                        receiver: Box::new(rec),
                        field_index: idx,
                        field_name: field.name.clone(),
                        is_class_field: false,
                        is_weak: false,
                    },
                    ty: Ty::Bool,
                    span,
                };
            }
            _ => {}
        }

        // Labeled tuple fields
        if let Ty::Tuple(fields) = &rec_ty
            && let Some((idx, f)) = fields
                .iter()
                .enumerate()
                .find(|(_, f)| f.label.as_deref() == Some(field.name.as_str()))
        {
            return HirExpr {
                kind: HirExprKind::TupleIndex {
                    receiver: Box::new(rec),
                    index: idx as u32,
                },
                ty: f.ty.clone(),
                span,
            };
        }

        // Check bound method value (`self.acquire`, `tracer.startSpan`, `sub.drop`)!
        if let Some(nom) = rec_ty.nominal_def() {
            // Check `Drop.drop` bound method prohibition (`guide/src/structs-and-classes.md#classes-identity-and-mutable-state`)!
            if field.name == "drop"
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            // Check stored fields & computed properties on Struct / Class
            if let Ty::Struct { def, args } = &rec_ty
                && let Some(s) = self.ctx.structs.get(def).cloned()
            {
                let mut subst = HashMap::new();
                for (gp, a) in s.generics.iter().zip(args.iter()) {
                    subst.insert(gp.id, a.clone());
                }
                if let Some(f) = s.fields.iter().find(|f| f.name == field.name) {
                    if s.module_id != self.module_id && !f.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "field `{}` of struct `{}` is private",
                                f.name, s.name
                            ))
                            .with_code("E0339")
                            .with_primary_label(field.span, "private field"),
                        );
                    }
                    return HirExpr {
                        kind: HirExprKind::FieldAccess {
                            receiver: Box::new(rec),
                            field_index: f.index,
                            field_name: f.name.clone(),
                            is_class_field: false,
                            is_weak: false,
                        },
                        ty: f.ty.substitute(&subst, None),
                        span,
                    };
                }
                if let Some(cp) = s.computed_props.iter().find(|cp| cp.name == field.name) {
                    if s.module_id != self.module_id && !cp.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "property `{}` of struct `{}` is private",
                                cp.name, s.name
                            ))
                            .with_code("E0339")
                            .with_primary_label(field.span, "private property"),
                        );
                    }
                    return HirExpr {
                        kind: HirExprKind::ComputedPropAccess {
                            receiver: Box::new(rec),
                            prop_def: cp.def_id,
                        },
                        ty: cp.ty.substitute(&subst, None),
                        span,
                    };
                }
            }
            if let Ty::Class { def, args } = &rec_ty
                && let Some(c) = self.ctx.classes.get(def).cloned()
            {
                let mut subst = HashMap::new();
                for (gp, a) in c.generics.iter().zip(args.iter()) {
                    subst.insert(gp.id, a.clone());
                }
                if let Some(f) = c.fields.iter().find(|f| f.name == field.name) {
                    if c.module_id != self.module_id && !f.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "field `{}` of class `{}` is private",
                                f.name, c.name
                            ))
                            .with_code("E0339")
                            .with_primary_label(field.span, "private field"),
                        );
                    }
                    return HirExpr {
                        kind: HirExprKind::FieldAccess {
                            receiver: Box::new(rec),
                            field_index: f.index,
                            field_name: f.name.clone(),
                            is_class_field: true,
                            is_weak: f.is_weak,
                        },
                        ty: f.ty.substitute(&subst, None),
                        span,
                    };
                }
                if let Some(cp) = c.computed_props.iter().find(|cp| cp.name == field.name) {
                    if c.module_id != self.module_id && !cp.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "property `{}` of class `{}` is private",
                                cp.name, c.name
                            ))
                            .with_code("E0339")
                            .with_primary_label(field.span, "private property"),
                        );
                    }
                    return HirExpr {
                        kind: HirExprKind::ComputedPropAccess {
                            receiver: Box::new(rec),
                            prop_def: cp.def_id,
                        },
                        ty: cp.ty.substitute(&subst, None),
                        span,
                    };
                }
            }

            // Check zero-arg / unique inherent method reference (`self.acquire`, `tracer.startSpan`, `gate.enter`)!
            if let Some(methods) = self.ctx.inherent_methods.get(&nom) {
                let cands: Vec<DefId> = methods
                    .iter()
                    .copied()
                    .filter(|&m| {
                        !self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == field.name
                    })
                    .collect();
                if cands.len() == 1 {
                    let mdef = cands[0];
                    let sig = &self.ctx.funcs[&mdef];
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "method `{}` on `{}` is private",
                                sig.callable_key,
                                self.ctx.def_name(nom)
                            ))
                            .with_code("E0339")
                            .with_primary_label(field.span, "private method"),
                        );
                    }
                    let fn_ty = Ty::Fn {
                        params: sig.params.iter().map(|p| p.ty.clone()).collect(),
                        ret: Box::new(sig.ret_ty.clone()),
                        param_sending: sig.params.iter().map(|p| p.is_sending).collect(),
                        ret_sending: sig.ret_sending,
                    };
                    return HirExpr {
                        kind: HirExprKind::FuncRef {
                            def_id: mdef,
                            receiver: Some(Box::new(rec)),
                            type_args: vec![],
                        },
                        ty: fn_ty,
                        span,
                    };
                }
            }
        }

        if !rec_ty.is_error() {
            self.bag.emit(
                Diagnostic::error(format!(
                    "value of type `{}` has no member `{}`",
                    self.ctx.display_ty(&rec_ty),
                    field.name
                ))
                .with_code("E0341")
                .with_primary_label(field.span, "unknown field or property"),
            );
        }
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
    }

    fn check_optional_chain(
        &mut self,
        receiver: &Expr,
        member: &OptionalMember,
        span: Span,
    ) -> HirExpr {
        let rec = self.check_expr(receiver, None);
        let rec_ty = self.where_env.normalize(self.ctx, &rec.ty);

        // Strict separation of `?.` vs `Result` `?` (`guide/src/error-handling.md#chaining-after-`)!
        if matches!(rec_ty, Ty::Result { .. }) {
            let mname = match member {
                OptionalMember::Field(f) => f.name.clone(),
                OptionalMember::TupleIndex { index, .. } => index.to_string(),
            };
            self.bag.emit(
                Diagnostic::error(format!(
                    "optional chaining `?.` requires an optional `T?`, but receiver has `Result` type `{}`",
                    self.ctx.display_ty(&rec_ty)
                ))
                .with_code("E0360")
                .with_primary_label(span, "cannot use `?.` on a `Result`")
                .with_help(format!("propagate the result first with parentheses: `(expr?).{mname}`")),
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        }

        let inner_ty = match rec_ty {
            Ty::Optional(inner) => *inner,
            Ty::Error => {
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "optional chaining `?.` requires an optional receiver, found `{}`",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0360")
                    .with_primary_label(span, "use `.` instead of `?.` on a non-optional value"),
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
        };

        // Resolve member on `inner_ty`, then flatten `Optional` (`String` -> `String?`,
        // `String?` -> `String?`, `String??` -> `String??`, `guide/src/enums-and-matching.md#4-optional-chaining-`)!
        match member {
            OptionalMember::TupleIndex {
                index,
                span: index_span,
            } => {
                let member_ty = match &inner_ty {
                    Ty::Tuple(fields) => fields
                        .get(*index as usize)
                        .map(|f| f.ty.clone())
                        .unwrap_or_else(|| {
                            self.bag.emit(
                                Diagnostic::error(format!("tuple index `.{index}` out of range"))
                                    .with_code("E0355")
                                    .with_primary_label(*index_span, "out of range"),
                            );
                            Ty::Error
                        }),
                    _ => Ty::Error,
                };
                let (result_ty, flattens) = flatten_optional_chain(member_ty);
                HirExpr {
                    kind: HirExprKind::OptionalChainTupleIndex {
                        receiver: Box::new(rec),
                        index: *index,
                        flattens_optional: flattens,
                    },
                    ty: result_ty,
                    span,
                }
            }
            OptionalMember::Field(field) => {
                let (field_index, is_class, is_weak, member_ty) = match &inner_ty {
                    Ty::Struct { def, args } => {
                        if let Some(s) = self.ctx.structs.get(def)
                            && let Some(f) = s.fields.iter().find(|f| f.name == field.name)
                        {
                            if s.module_id != self.module_id && !f.vis.is_pub() {
                                self.bag.emit(
                                    Diagnostic::error(format!(
                                        "field `{}` of struct `{}` is private",
                                        f.name, s.name
                                    ))
                                    .with_code("E0339")
                                    .with_primary_label(field.span, "private field"),
                                );
                            }
                            let mut subst = HashMap::new();
                            for (gp, a) in s.generics.iter().zip(args.iter()) {
                                subst.insert(gp.id, a.clone());
                            }
                            (f.index, false, false, f.ty.substitute(&subst, None))
                        } else {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "type `{}` has no field `{}`",
                                    self.ctx.display_ty(&inner_ty),
                                    field.name
                                ))
                                .with_code("E0341")
                                .with_primary_label(field.span, "unknown field"),
                            );
                            return HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span,
                            };
                        }
                    }
                    Ty::Class { def, args } => {
                        if let Some(c) = self.ctx.classes.get(def)
                            && let Some(f) = c.fields.iter().find(|f| f.name == field.name)
                        {
                            if c.module_id != self.module_id && !f.vis.is_pub() {
                                self.bag.emit(
                                    Diagnostic::error(format!(
                                        "field `{}` of class `{}` is private",
                                        f.name, c.name
                                    ))
                                    .with_code("E0339")
                                    .with_primary_label(field.span, "private field"),
                                );
                            }
                            let mut subst = HashMap::new();
                            for (gp, a) in c.generics.iter().zip(args.iter()) {
                                subst.insert(gp.id, a.clone());
                            }
                            (f.index, true, f.is_weak, f.ty.substitute(&subst, None))
                        } else {
                            self.bag.emit(
                                Diagnostic::error(format!(
                                    "class `{}` has no field `{}`",
                                    self.ctx.display_ty(&inner_ty),
                                    field.name
                                ))
                                .with_code("E0341")
                                .with_primary_label(field.span, "unknown field"),
                            );
                            return HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span,
                            };
                        }
                    }
                    _ => {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "type `{}` has no field `{}`",
                                self.ctx.display_ty(&inner_ty),
                                field.name
                            ))
                            .with_code("E0341")
                            .with_primary_label(field.span, "unknown field"),
                        );
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                };
                let (result_ty, flattens) = flatten_optional_chain(member_ty);
                HirExpr {
                    kind: HirExprKind::OptionalChainField {
                        receiver: Box::new(rec),
                        field_index,
                        field_name: field.name.clone(),
                        is_class_field: is_class,
                        is_weak,
                        flattens_optional: flattens,
                    },
                    ty: result_ty,
                    span,
                }
            }
        }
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
                        .with_help("use `text.utf8[i]`, `text.slice(utf8: range)`, or iterate with `for ch in text`"),
                );
                HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                }
            }
            Ty::Error => HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            },
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "type `{}` does not support subscript indexing",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0342")
                    .with_primary_label(span, "cannot index this type"),
                );
                HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                }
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

        let saved_ret = self.ret_ty.clone();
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
                && let Some(t) = eps.get(i)
            {
                t.clone()
            } else {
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
        let target_ret = explicit_ret.clone().or_else(|| exp_ret.cloned());
        if let Some(tr) = &target_ret {
            self.ret_ty = tr.clone();
        } else {
            self.ret_ty = Ty::Void;
        }

        let hbody = self.check_block(body, target_ret.as_ref());
        let inferred_ret = if let Some(er) = explicit_ret {
            er
        } else if let Some(tail) = &hbody.tail_expr {
            tail.ty.clone()
        } else if let Some(r) = find_first_return_ty(&hbody) {
            r
        } else {
            exp_ret
                .filter(|t| !matches!(t, Ty::Infer(_)))
                .cloned()
                .unwrap_or(Ty::Void)
        };

        self.scopes.pop();
        let (_, captures) = self
            .closure_capture_frames
            .pop()
            .unwrap_or((capture_start, Vec::new()));
        let closure_locals: Vec<HirLocal> = self.locals[capture_start..].to_vec();

        self.ret_ty = saved_ret;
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            if let Some(nom) = rec_ty.nominal_def()
                && let Some(methods) = self.ctx.inherent_methods.get(&nom)
            {
                let matching_base: Vec<DefId> = methods
                    .iter()
                    .copied()
                    .filter(|&m| self.ctx.funcs[&m].name == name.name)
                    .collect();
                if let Some(mdef) = resolve_selector_in_list(self.ctx, &matching_base, &label_opts)
                {
                    let sig = &self.ctx.funcs[&mdef];
                    if sig.module_id != self.module_id && !sig.vis.is_pub() {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "method `{}` on `{}` is private",
                                sig.callable_key,
                                self.ctx.def_name(nom)
                            ))
                            .with_code("E0339")
                            .with_primary_label(span, "private method"),
                        );
                    }
                    let fn_ty = Ty::func(
                        sig.params.iter().map(|p| p.ty.clone()).collect(),
                        sig.ret_ty.clone(),
                    );
                    return HirExpr {
                        kind: HirExprKind::FuncRef {
                            def_id: mdef,
                            receiver: Some(Box::new(hrec)),
                            type_args: vec![],
                        },
                        ty: fn_ty,
                        span,
                    };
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
                let sig = self.ctx.funcs[&fdef].clone();
                let raw_fn_ty = Ty::func(
                    sig.params.iter().map(|p| p.ty.clone()).collect(),
                    sig.ret_ty.clone(),
                );
                let mut subst = HashMap::new();
                if let Some(exp) = expected {
                    self.unify_into_subst(&raw_fn_ty, exp, &mut subst);
                }
                let fn_ty = raw_fn_ty.substitute(&subst, None);
                let type_args: Vec<Ty> = sig
                    .generics
                    .iter()
                    .map(|g| subst.get(&g.id).cloned().unwrap_or(Ty::Error))
                    .collect();
                return HirExpr {
                    kind: HirExprKind::FuncRef {
                        def_id: fdef,
                        receiver: None,
                        type_args,
                    },
                    ty: fn_ty,
                    span,
                };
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
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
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
                && let Some(target_mid) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.imported_names.get(&mod_ident.name).copied())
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
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                    return self.check_type_construction(
                        tdef,
                        &explicit_type_args,
                        args,
                        &arg_labels,
                        &arg_spans,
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
                    &arg_spans,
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
                        expected,
                        span,
                    ),
                    FreeCallResolution::Error => HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    },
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
                && let Some(target_mid) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.imported_names.get(&mod_ident.name).copied())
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
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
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
                && let Some(target_mid) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.imported_names.get(&mod_ident.name).copied())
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
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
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
                && let Some(tdef) = self.lookup_type_def_unqualified(&ty_ident.name)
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
                && let Some(tdef) = self.lookup_type_def_unqualified(&ty_ident.name)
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
                && crate::module_loader::stdlib_module_id(&mod_ident.name).is_some()
                && !self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .is_some_and(|m| m.imported_names.contains_key(&mod_ident.name))
            {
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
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
                expected,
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
                return self.check_indirect_call(fn_expr, args, &arg_labels, span);
            }
            if let Some(ik) = IntKind::from_name(&ident.name) {
                let mut hargs = Vec::new();
                for a in args {
                    hargs.push(self.check_expr(&a.value, None));
                }
                let is_exactly =
                    arg_labels.len() == 1 && arg_labels[0].as_deref() == Some("exactly");
                let ret_ty = if is_exactly {
                    Ty::optional(Ty::Int(ik))
                } else {
                    Ty::Int(ik)
                };
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Indirect,
                        args: hargs,
                    },
                    ty: ret_ty,
                    span,
                };
            }
            if ident.name == "Float64" {
                let mut hargs = Vec::new();
                for a in args {
                    hargs.push(self.check_expr(&a.value, None));
                }
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Indirect,
                        args: hargs,
                    },
                    ty: Ty::Float64,
                    span,
                };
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            if let Some(tdef) = self.lookup_type_def_unqualified(&ident.name) {
                return self.check_type_construction(
                    tdef,
                    &explicit_type_args,
                    args,
                    &arg_labels,
                    &arg_spans,
                    span,
                );
            }
            return match resolve_unqualified_call(
                self.ctx,
                self.module_id,
                &ident.name,
                &arg_labels,
                span,
                &arg_spans,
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
                    expected,
                    span,
                ),
                FreeCallResolution::Error => HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                },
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
                && let Some(target_mid) = self
                    .ctx
                    .modules
                    .get(&self.module_id)
                    .and_then(|m| m.imported_names.get(&mod_ident.name).copied())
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
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
                return self.check_type_construction(
                    tdef,
                    &targs,
                    args,
                    &arg_labels,
                    &arg_spans,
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
                if let Some(tdef) = self.lookup_type_def_unqualified(&ident.name) {
                    return self.check_type_construction(
                        tdef,
                        &targs,
                        args,
                        &arg_labels,
                        &arg_spans,
                        span,
                    );
                }
            }
        }

        // Case F: General indirect call `(getClosure())(args)`
        let fn_expr = self.check_expr(callee, None);
        self.check_indirect_call(fn_expr, args, &arg_labels, span)
    }

    fn lookup_type_def_unqualified(&mut self, name: &str) -> Option<DefId> {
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
            return Some(id);
        }
        None
    }

    fn check_contextual_enum_call(
        &mut self,
        member: &ast::Ident,
        args: &[CallArg],
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let Some(exp) = expected else {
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
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        };
        if exp.is_error() {
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        }

        // If `exp` is `Result<Infer, E>` or `Result<T, Infer>`, refine it from payload args!
        let mut resolved_exp = exp.clone();
        if let Some((enum_def, tag, payload_tys)) =
            self.resolve_enum_case(&resolved_exp, &member.name)
        {
            if payload_tys.len() != args.len() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "enum case `.{}` expects {} argument(s), found {}",
                        member.name,
                        payload_tys.len(),
                        args.len()
                    ))
                    .with_code("E0351")
                    .with_primary_label(span, "wrong number of payload arguments"),
                );
            }
            let mut hargs = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                if let Some(lbl) = &a.label {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "unexpected argument label `{}:` on enum case payload",
                            lbl.name
                        ))
                        .with_code("E0236")
                        .with_primary_label(lbl.span, "enum payloads are unlabeled"),
                    );
                }
                let p_exp = payload_tys.get(i).filter(|t| !matches!(t, Ty::Infer(_)));
                let ha = self.check_expr(&a.value, p_exp);
                if let Some(pt) = payload_tys.get(i) {
                    if !matches!(pt, Ty::Infer(_)) {
                        self.check_assignable(pt, &ha.ty, a.span, "enum payload");
                    } else if let Ty::Result { ok, err } = &mut resolved_exp {
                        if tag == 0 && matches!(ok.as_ref(), Ty::Infer(_)) {
                            **ok = ha.ty.clone();
                        } else if tag == 1 && matches!(err.as_ref(), Ty::Infer(_)) {
                            **err = ha.ty.clone();
                        }
                    } else if let Ty::Optional(inner) = &mut resolved_exp
                        && tag == 1
                        && matches!(inner.as_ref(), Ty::Infer(_))
                    {
                        **inner = ha.ty.clone();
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
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
    }

    fn check_type_construction(
        &mut self,
        mut tdef: DefId,
        type_args: &[Ty],
        args: &[CallArg],
        arg_labels: &[Option<String>],
        arg_spans: &[Span],
        span: Span,
    ) -> HirExpr {
        // Unwrap typealias preserving original nominal owner (`guide/src/traits-and-generics.md#coherence-one-field-wrappers-and-typealias`)!
        let mut targs = type_args.to_vec();
        if let Some(ta) = self.ctx.type_aliases.get(&tdef).cloned() {
            let mut subst = HashMap::new();
            for (gp, a) in ta.generics.iter().zip(targs.iter()) {
                subst.insert(gp.id, a.clone());
            }
            let expanded = ta.target.substitute(&subst, None);
            if matches!(expanded, Ty::Dict(_, _)) && args.is_empty() {
                return HirExpr {
                    kind: HirExprKind::DictLit(vec![]),
                    ty: expanded,
                    span,
                };
            }
            if let Some(nom) = expanded.nominal_def() {
                tdef = nom;
                targs = match expanded {
                    Ty::Struct { args, .. }
                    | Ty::Class { args, .. }
                    | Ty::Enum { args, .. }
                    | Ty::Opaque { args, .. } => args,
                    _ => vec![],
                };
            }
        }

        // Built-in opaque runtime handle constructors: `Atomic(0)`, `Mutex(val)`, `Semaphore(n)`, `Service<State>()`, `Channel<T>()`
        if let Some(wk) = WellKnown::from_def_id(tdef) {
            return self.check_builtin_opaque_ctor(wk, &targs, args, span);
        }

        // 1. Check explicit `init` declarations first (`guide/src/structs-and-classes.md`)!
        if let Some(inits) = self.ctx.explicit_inits.get(&tdef).cloned()
            && !inits.is_empty()
        {
            for idef in &inits {
                let sig = self.ctx.funcs[idef].clone();
                if let Some(mapping) = match_call_labels(&sig, arg_labels) {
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
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                    return self
                        .check_resolved_fn_call(*idef, None, &targs, args, &mapping, None, span);
                }
            }
            emit_label_mismatch(
                self.ctx,
                &self.ctx.def_name(tdef),
                arg_labels,
                span,
                arg_spans,
                &inits,
                self.bag,
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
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
                            .with_primary_label(arg_spans[i], "private field label not accepted by importers"),
                        );
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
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
                            arg_spans[ai],
                            "unexpected or out-of-order argument label",
                        ),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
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
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
                fi += 1;
            }

            if !self.check_explicit_type_arg_arity(&s.name, s.generics.len(), targs.len(), span) {
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();
            for (gp, a) in s.generics.iter().zip(targs.iter()) {
                subst.insert(gp.id, a.clone());
            }
            let mut hargs = Vec::with_capacity(args.len());
            for (ai, f) in &matched_fields {
                let fty = f.ty.substitute(&subst, None);
                let ha = self.check_expr(&args[*ai].value, Some(&fty));
                self.unify_into_subst(&f.ty, &ha.ty, &mut subst);
                let resolved_fty = f.ty.substitute(&subst, None);
                self.check_assignable(&resolved_fty, &ha.ty, args[*ai].span, "field value");
                hargs.push(ha);
            }
            let final_targs: Vec<Ty> = s
                .generics
                .iter()
                .map(|gp| subst.get(&gp.id).cloned().unwrap_or(Ty::Error))
                .collect();
            self.check_generic_param_bounds(&s.name, &s.generics, &final_targs, span);
            return HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::StructInit {
                        struct_def: tdef,
                        type_args: final_targs.clone(),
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            let Some(init_def) = c.synthesized_init else {
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            };
            let sig = self.ctx.funcs[&init_def].clone();
            if let Some(mapping) = match_call_labels(&sig, arg_labels) {
                if !self.check_explicit_type_arg_arity(&c.name, c.generics.len(), targs.len(), span)
                {
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
                let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();
                for (gp, a) in c.generics.iter().zip(targs.iter()) {
                    subst.insert(gp.id, a.clone());
                }
                let mut hargs = Vec::with_capacity(args.len());
                for (ai, &pi) in mapping.iter().enumerate() {
                    let fty = sig.params[pi].ty.substitute(&subst, None);
                    let ha = self.check_expr(&args[ai].value, Some(&fty));
                    self.unify_into_subst(&sig.params[pi].ty, &ha.ty, &mut subst);
                    let resolved_fty = sig.params[pi].ty.substitute(&subst, None);
                    self.check_assignable(&resolved_fty, &ha.ty, args[ai].span, "field value");
                    hargs.push(ha);
                }
                let final_targs: Vec<Ty> = c
                    .generics
                    .iter()
                    .map(|gp| subst.get(&gp.id).cloned().unwrap_or(Ty::Error))
                    .collect();
                self.check_generic_param_bounds(&c.name, &c.generics, &final_targs, span);
                return HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::ClassInit {
                            class_def: tdef,
                            type_args: final_targs.clone(),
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
                arg_spans,
                &[init_def],
                self.bag,
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        }

        self.bag.emit(
            Diagnostic::error(format!(
                "`{}` cannot be constructed directly",
                self.ctx.def_name(tdef)
            ))
            .with_code("E0364")
            .with_primary_label(span, "not constructible"),
        );
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
    }

    fn check_builtin_opaque_ctor(
        &mut self,
        wk: WellKnown,
        type_args: &[Ty],
        args: &[CallArg],
        span: Span,
    ) -> HirExpr {
        match wk {
            WellKnown::Atomic => {
                let mut hargs = Vec::new();
                if args.len() == 1 {
                    let a0 = self.check_expr(&args[0].value, Some(&Ty::int()));
                    self.check_assignable(&Ty::int(), &a0.ty, args[0].span, "Atomic initial value");
                    hargs.push(a0);
                } else {
                    self.bag.emit(
                        Diagnostic::error("`Atomic` requires 1 initial `Int` argument")
                            .with_code("E0236")
                            .with_primary_label(span, "expected `Atomic(0)`"),
                    );
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Direct {
                            def_id: wk.def_id(),
                            type_args: vec![Ty::int()],
                        },
                        args: hargs,
                    },
                    ty: Ty::well_known_opaque(WellKnown::Atomic, vec![Ty::int()]),
                    span,
                }
            }
            WellKnown::Mutex => {
                let mut hargs = Vec::new();
                let inner_ty = if args.len() == 1 {
                    let a0 = self.check_expr(&args[0].value, type_args.first());
                    let t = a0.ty.clone();
                    if !t.is_error()
                        && !satisfies_trait(self.ctx, &t, WellKnown::Send.def_id(), &self.where_env)
                    {
                        self.bag.emit(
                            Diagnostic::error(format!(
                                "`Mutex` payload type `{}` must conform to `Send`",
                                self.ctx.display_ty(&t)
                            ))
                            .with_code("E0370")
                            .with_primary_label(args[0].span, "not `Send`"),
                        );
                    }
                    hargs.push(a0);
                    t
                } else {
                    type_args.first().cloned().unwrap_or(Ty::Error)
                };
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Direct {
                            def_id: wk.def_id(),
                            type_args: vec![inner_ty.clone()],
                        },
                        args: hargs,
                    },
                    ty: Ty::well_known_opaque(WellKnown::Mutex, vec![inner_ty]),
                    span,
                }
            }
            WellKnown::Semaphore => {
                let mut hargs = Vec::new();
                for a in args {
                    hargs.push(self.check_expr(&a.value, Some(&Ty::int())));
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Direct {
                            def_id: wk.def_id(),
                            type_args: vec![],
                        },
                        args: hargs,
                    },
                    ty: Ty::well_known_opaque(WellKnown::Semaphore, vec![]),
                    span,
                }
            }
            WellKnown::Service => {
                let state_ty = type_args.first().cloned().unwrap_or(Ty::Error);
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Direct {
                            def_id: wk.def_id(),
                            type_args: vec![state_ty.clone()],
                        },
                        args: vec![],
                    },
                    ty: Ty::well_known_opaque(WellKnown::Service, vec![state_ty]),
                    span,
                }
            }
            WellKnown::Channel => {
                let elem_ty = type_args.first().cloned().unwrap_or(Ty::Error);
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Direct {
                            def_id: wk.def_id(),
                            type_args: vec![elem_ty.clone()],
                        },
                        args: vec![],
                    },
                    ty: Ty::well_known_opaque(WellKnown::Channel, vec![elem_ty]),
                    span,
                }
            }
            WellKnown::Cancellation | WellKnown::Hasher => {
                if !args.is_empty() {
                    let cname = if wk == WellKnown::Hasher {
                        "Hasher"
                    } else {
                        "Cancellation"
                    };
                    self.bag.emit(
                        Diagnostic::error(format!("`{cname}()` takes no arguments"))
                            .with_code("E0236")
                            .with_primary_label(span, "expected 0 arguments"),
                    );
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Direct {
                            def_id: wk.def_id(),
                            type_args: vec![],
                        },
                        args: vec![],
                    },
                    ty: Ty::well_known_opaque(wk, vec![]),
                    span,
                }
            }
            WellKnown::Pool => {
                let mut hargs = Vec::new();
                let label_ok =
                    args.len() == 1 && args[0].label.as_ref().is_some_and(|l| l.name == "limit");
                if label_ok {
                    let a0 = self.check_expr(&args[0].value, Some(&Ty::int()));
                    self.check_assignable(&Ty::int(), &a0.ty, args[0].span, "Pool limit");
                    hargs.push(a0);
                } else {
                    self.bag.emit(
                        Diagnostic::error("`tasks.Pool` requires a single `limit: Int` argument")
                            .with_code("E0236")
                            .with_primary_label(span, "expected `tasks.Pool(limit: 64)`"),
                    );
                }
                HirExpr {
                    kind: HirExprKind::Call {
                        callee: None,
                        receiver: None,
                        target: CallTarget::Direct {
                            def_id: WellKnown::PoolCtor.def_id(),
                            type_args: vec![],
                        },
                        args: hargs,
                    },
                    ty: Ty::well_known_opaque(WellKnown::Pool, vec![]),
                    span,
                }
            }
            _ => HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            },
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
            .or_else(|| match expected {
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
                target: CallTarget::Direct {
                    def_id: WellKnown::SetCtor.def_id(),
                    type_args: vec![elem_ty.clone()],
                },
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
        // 1. `Set.from(_:)` / `Set<T>.from(_:)`
        if type_name == "Set" && member.name == "from" {
            if args.len() != 1 || arg_labels[0].is_some() {
                self.bag.emit(
                    Diagnostic::error("`Set.from(_:)` expects one unlabeled array argument")
                        .with_code("E0236")
                        .with_primary_label(span, "expected `Set.from(items)`"),
                );
                return Some(HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                });
            }
            let expected_elem = recv_targs.first().cloned().or_else(|| match expected {
                Some(Ty::Set(inner)) => Some((**inner).clone()),
                _ => None,
            });
            let exp_arr = expected_elem.as_ref().map(|e| Ty::array(e.clone()));
            let ha = self.check_expr(&args[0].value, exp_arr.as_ref());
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
                    target: CallTarget::Direct {
                        def_id: WellKnown::SetFromMethod.def_id(),
                        type_args: vec![elem_ty.clone()],
                    },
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
                return Some(HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                });
            }
            let u64_ty = Ty::Int(IntKind::UInt64);
            let ha = self.check_expr(&args[0].value, Some(&u64_ty));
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
                    target: CallTarget::Direct {
                        def_id: WellKnown::Float64FromBitsMethod.def_id(),
                        type_args: vec![],
                    },
                    args: vec![ha],
                },
                ty: Ty::Float64,
                span,
            });
        }

        // 1c. `String.fromUtf8(_ bytes: [UInt8]) -> String?`
        // 1d. `String.fromUtf8Lossy(_ bytes: [UInt8]) -> String`
        if type_name == "String" && (member.name == "fromUtf8" || member.name == "fromUtf8Lossy") {
            let is_lossy = member.name == "fromUtf8Lossy";
            let label_sig = if is_lossy {
                "String.fromUtf8Lossy(_:)"
            } else {
                "String.fromUtf8(_:)"
            };
            if args.len() != 1 || arg_labels[0].is_some() {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{label_sig}` expects one unlabeled `[UInt8]` argument"
                    ))
                    .with_code("E0236")
                    .with_primary_label(
                        span,
                        format!(
                            "expected `{}(bytes)`",
                            if is_lossy {
                                "String.fromUtf8Lossy"
                            } else {
                                "String.fromUtf8"
                            }
                        ),
                    ),
                );
                return Some(HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                });
            }
            let u8_arr_ty = Ty::array(Ty::Int(IntKind::UInt8));
            let ha = self.check_expr(&args[0].value, Some(&u8_arr_ty));
            if ha.ty != Ty::Error && ha.ty != u8_arr_ty {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "`{label_sig}` expects `[UInt8]`, found `{}`",
                        self.ctx.display_ty(&ha.ty)
                    ))
                    .with_code("E0371")
                    .with_primary_label(arg_spans[0], "expected `[UInt8]`"),
                );
            }
            let (wk, ret_ty) = if is_lossy {
                (WellKnown::StringFromUtf8LossyMethod, Ty::String)
            } else {
                (WellKnown::StringFromUtf8Method, Ty::optional(Ty::String))
            };
            return Some(HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::Direct {
                        def_id: wk.def_id(),
                        type_args: vec![],
                    },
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
                let e = recv_targs.first().cloned().or_else(|| match expected {
                    Some(Ty::Array(inner)) => Some((**inner).clone()),
                    _ => None,
                })?;
                Ty::array(e)
            }
            "Set" => {
                let e = recv_targs.first().cloned().or_else(|| match expected {
                    Some(Ty::Set(inner)) => Some((**inner).clone()),
                    _ => None,
                })?;
                Ty::set(e)
            }
            "Dictionary" | "Map" => {
                let (k, v) = if recv_targs.len() >= 2 {
                    (recv_targs[0].clone(), recv_targs[1].clone())
                } else if let Some(Ty::Dict(k, v)) = expected {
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
                    target: CallTarget::Direct {
                        def_id: WellKnown::DefaultValueMethod.def_id(),
                        type_args: vec![target_ty.clone()],
                    },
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
            if let Some(mapping) = match_call_labels(&sig, arg_labels) {
                return Some(self.check_trait_method_call(
                    None,
                    &target_ty,
                    None,
                    WellKnown::Decode.def_id(),
                    WellKnown::DecodeMethod.def_id(),
                    method_targs,
                    args,
                    &mapping,
                    expected,
                    false,
                    span,
                ));
            }
        }

        None
    }

    fn nominal_generics(&self, tdef: DefId) -> Vec<crate::hir::HirGenericParam> {
        if let Some(s) = self.ctx.structs.get(&tdef) {
            return s.generics.clone();
        }
        if let Some(c) = self.ctx.classes.get(&tdef) {
            return c.generics.clone();
        }
        if let Some(e) = self.ctx.enums.get(&tdef) {
            return e.generics.clone();
        }
        if let Some(o) = self.ctx.opaques.get(&tdef) {
            return o.generics.clone();
        }
        if let Some(ta) = self.ctx.type_aliases.get(&tdef) {
            return ta.generics.clone();
        }
        Vec::new()
    }

    fn check_explicit_type_arg_arity(
        &mut self,
        type_name: &str,
        expected: usize,
        found: usize,
        span: Span,
    ) -> bool {
        if found == 0 || found == expected {
            return true;
        }
        self.bag.emit(
            Diagnostic::error(format!(
                "wrong number of generic arguments for `{type_name}`: expected {expected}, found {found}"
            ))
            .with_code("E0367")
            .with_primary_label(span, format!("expected {expected} generic argument(s)")),
        );
        false
    }

    fn check_generic_param_bounds(
        &mut self,
        owner_name: &str,
        generics: &[crate::hir::HirGenericParam],
        targs: &[Ty],
        span: Span,
    ) {
        for (gp, ty) in generics.iter().zip(targs.iter()) {
            if ty.is_error() || ty.contains_infer() {
                continue;
            }
            for &req_trait in &gp.bounds {
                if !satisfies_trait(self.ctx, ty, req_trait, &self.where_env) {
                    let extra_note = if req_trait == WellKnown::Send.def_id() {
                        self.explain_non_send(ty)
                    } else {
                        None
                    };
                    let mut diag = Diagnostic::error(format!(
                        "type `{}` does not satisfy required bound `{}` for parameter `{}` of `{owner_name}`",
                        self.ctx.display_ty(ty),
                        self.ctx.def_name(req_trait),
                        gp.name,
                    ))
                    .with_code("E0368")
                    .with_primary_label(
                        span,
                        format!(
                            "`{}` does not conform to `{}`",
                            self.ctx.display_ty(ty),
                            self.ctx.def_name(req_trait)
                        ),
                    );
                    if let Some(note) = extra_note {
                        diag = diag.with_note(note);
                    }
                    self.bag.emit(diag);
                }
            }
        }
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
        // 1. Enum variant constructor (`Job.pending(buf)`, `ConfigError.input(e)`, `Result<Int, Never>.ok(42)`)
        if let Some(einfo) = self.ctx.enums.get(&tdef).cloned()
            && let Some(c) = einfo.cases.iter().find(|c| c.name == member.name)
        {
            if !self.check_explicit_type_arg_arity(
                &einfo.name,
                einfo.generics.len(),
                recv_targs.len(),
                span,
            ) {
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            let mut subst = HashMap::new();
            for (gp, a) in einfo.generics.iter().zip(recv_targs.iter()) {
                subst.insert(gp.id, a.clone());
            }
            // Also seed from expected type if available!
            if let Some(exp) = expected {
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
            let mut hargs = Vec::with_capacity(args.len());
            for (i, a) in args.iter().enumerate() {
                let p_exp = c.payload.get(i).map(|p| p.substitute(&subst, None));
                let ha = self.check_expr(&a.value, p_exp.as_ref().filter(|t| !t.contains_infer()));
                if let Some(pt) = c.payload.get(i) {
                    self.unify_into_subst(pt, &ha.ty, &mut subst);
                    let resolved = pt.substitute(&subst, None);
                    self.check_assignable(&resolved, &ha.ty, a.span, "enum payload");
                }
                hargs.push(ha);
            }
            let final_args: Vec<Ty> = einfo
                .generics
                .iter()
                .map(|gp| subst.get(&gp.id).cloned().unwrap_or(Ty::Error))
                .collect();
            self.check_generic_param_bounds(&einfo.name, &einfo.generics, &final_args, span);
            let result_ty = if tdef == WellKnown::Result.def_id() {
                Ty::result(
                    final_args.first().cloned().unwrap_or(Ty::Error),
                    final_args.get(1).cloned().unwrap_or(Ty::Error),
                )
            } else if tdef == WellKnown::Optional.def_id() {
                Ty::optional(final_args.first().cloned().unwrap_or(Ty::Error))
            } else {
                Ty::Enum {
                    def: tdef,
                    args: final_args,
                }
            };
            return HirExpr {
                kind: HirExprKind::Call {
                    callee: None,
                    receiver: None,
                    target: CallTarget::EnumVariant {
                        enum_def: tdef,
                        tag: c.tag,
                    },
                    args: hargs,
                },
                ty: result_ty,
                span,
            };
        }

        // 2. Static inherent method (`Port.parse(443)`, `Interval.create(low: 9, high: 2)`)
        if let Some(methods) = self.ctx.inherent_methods.get(&tdef).cloned() {
            let static_cands: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == member.name)
                .collect();
            for &mdef in &static_cands {
                let sig = self.ctx.funcs[&mdef].clone();
                if let Some(mapping) = match_call_labels(&sig, arg_labels) {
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
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                    let mut sig = sig;
                    let mut subst = HashMap::new();
                    let owner_param_ids: Vec<(TypeParamId, String)> = match &sig.owner_ty {
                        Some(
                            Ty::Struct { args: oargs, .. }
                            | Ty::Class { args: oargs, .. }
                            | Ty::Enum { args: oargs, .. }
                            | Ty::Opaque { args: oargs, .. },
                        ) => oargs
                            .iter()
                            .filter_map(|t| match t {
                                Ty::Param { id, name } => Some((*id, name.clone())),
                                _ => None,
                            })
                            .collect(),
                        _ => Vec::new(),
                    };
                    let owner_generics = self.nominal_generics(tdef);
                    let expected_owner_arity = if owner_param_ids.is_empty() {
                        owner_generics.len()
                    } else {
                        owner_param_ids.len()
                    };
                    if !self.check_explicit_type_arg_arity(
                        &self.ctx.def_name(tdef),
                        expected_owner_arity,
                        recv_targs.len(),
                        span,
                    ) {
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
                    }
                    for ((pid, _), ta) in owner_param_ids.iter().zip(recv_targs.iter()) {
                        subst.insert(*pid, ta.clone());
                    }
                    for (gp, ta) in sig.generics.iter().zip(method_targs.iter()) {
                        subst.insert(gp.id, ta.clone());
                    }
                    for (idx, (pid, pname)) in owner_param_ids.into_iter().enumerate() {
                        let nom_bounds = owner_generics
                            .get(idx)
                            .map(|g| g.bounds.as_slice())
                            .unwrap_or(&[]);
                        if let Some(existing) = sig.generics.iter_mut().find(|g| g.id == pid) {
                            for &b in nom_bounds {
                                if !existing.bounds.contains(&b) {
                                    existing.bounds.push(b);
                                }
                            }
                        } else {
                            sig.generics.push(crate::hir::HirGenericParam {
                                id: pid,
                                name: pname,
                                bounds: nom_bounds.to_vec(),
                            });
                        }
                    }
                    let target = if sig.is_external_ffi {
                        CallTarget::ExternalFfi {
                            module_id: sig.module_id,
                            c_symbol: sig.ffi_c_symbol.clone().unwrap_or_default(),
                            is_blocking: sig.ffi_is_blocking,
                        }
                    } else {
                        CallTarget::Direct {
                            def_id: mdef,
                            type_args: vec![],
                        }
                    };
                    return self.check_call_with_sig(
                        sig,
                        None,
                        None,
                        target,
                        subst,
                        &[],
                        args,
                        &mapping,
                        expected,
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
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
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        }

        // 4. Static trait method on concrete type (`Port.decode(from: reader)`)
        let target_ty = crate::collect::instantiate_nominal(
            self.ctx,
            tdef,
            recv_targs.to_vec(),
            span,
            self.bag,
        );
        for conf in self.ctx.conformances.clone() {
            if match_conformance_head(&conf.target_ty, &target_ty).is_some()
                && let Some(tinfo) = self.ctx.traits.get(&conf.trait_def).cloned()
            {
                for req_id in tinfo.methods {
                    let req = self.ctx.funcs[&req_id].clone();
                    if req.is_static
                        && req.name == member.name
                        && let Some(mapping) = match_call_labels(&req, arg_labels)
                    {
                        let impl_mid = conf
                            .method_impls
                            .get(&req.callable_key)
                            .copied()
                            .unwrap_or(req_id);
                        return self.check_resolved_fn_call(
                            impl_mid,
                            None,
                            method_targs,
                            args,
                            &mapping,
                            expected,
                            span,
                        );
                    }
                }
            }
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
                    target: CallTarget::Direct {
                        def_id: WellKnown::DefaultValueMethod.def_id(),
                        type_args: vec![target_ty.clone()],
                    },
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
            if let Some(mapping) = match_call_labels(&sig, arg_labels) {
                return self.check_trait_method_call(
                    None,
                    &target_ty,
                    None,
                    WellKnown::Decode.def_id(),
                    WellKnown::DecodeMethod.def_id(),
                    method_targs,
                    args,
                    &mapping,
                    expected,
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
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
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
        let bounds = self.where_env.bounds_of(self.ctx, &self_ty);
        for tdef in bounds {
            if let Some(tinfo) = self.ctx.traits.get(&tdef).cloned() {
                for req_id in tinfo.methods {
                    let req = self.ctx.funcs[&req_id].clone();
                    if req.is_static
                        && req.name == member.name
                        && let Some(mapping) = match_call_labels(&req, arg_labels)
                    {
                        return self.check_trait_method_call(
                            None,
                            &self_ty,
                            None,
                            tdef,
                            req_id,
                            method_targs,
                            args,
                            &mapping,
                            expected,
                            false,
                            span,
                        );
                    }
                }
            }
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
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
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
        let rec_ty = self.where_env.normalize(self.ctx, &hrec.ty);
        if matches!(rec_ty, Ty::Result { .. }) {
            self.bag.emit(
                Diagnostic::error(format!(
                    "optional chaining `?.` cannot be used on `Result` type `{}`",
                    self.ctx.display_ty(&rec_ty)
                ))
                .with_code("E0360")
                .with_primary_label(
                    span,
                    "propagate the `Result` with parentheses first: `(expr?).method(...)`",
                ),
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
        }
        let inner_ty = match rec_ty {
            Ty::Optional(inner) => *inner,
            Ty::Error => {
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            _ => {
                self.bag.emit(
                    Diagnostic::error("optional chaining `?.` requires an optional receiver")
                        .with_code("E0360")
                        .with_primary_label(span, "receiver is not optional"),
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
        };
        let dummy_inner = HirExpr {
            kind: HirExprKind::Error,
            ty: inner_ty,
            span: hrec.span,
        };
        let inner_call = self.check_instance_method_call(
            dummy_inner,
            method,
            type_args,
            args,
            arg_labels,
            arg_spans,
            expected,
            span,
        );
        let (result_ty, flattens) = flatten_optional_chain(inner_call.ty.clone());
        let (target, hargs) = match inner_call.kind {
            HirExprKind::Call { target, args, .. } => (target, args),
            _ => (CallTarget::Error, vec![]),
        };
        HirExpr {
            kind: HirExprKind::OptionalChainCall {
                receiver: Box::new(hrec),
                target,
                args: hargs,
                flattens_optional: flattens,
            },
            ty: result_ty,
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
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let rec_ty = self.where_env.normalize(self.ctx, &hrec.ty);
        if rec_ty.is_error() {
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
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
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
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
                if let Some(mapping) = match_call_labels(&sig, arg_labels) {
                    return self.check_builtin_method_call(
                        hrec, &rec_ty, mdef, type_args, args, &mapping, expected, span,
                    );
                }
            }
            if !matching_base.is_empty() {
                emit_label_mismatch(
                    self.ctx,
                    &method.name,
                    arg_labels,
                    span,
                    arg_spans,
                    &matching_base,
                    self.bag,
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
        }

        // 3. Inherent methods on nominal types (`Struct`, `Class`, `Enum`, `Opaque`)
        if let Some(nom) = rec_ty.nominal_def()
            && let Some(methods) = self.ctx.inherent_methods.get(&nom).cloned()
        {
            let matching_base: Vec<DefId> = methods
                .into_iter()
                .filter(|&m| {
                    !self.ctx.funcs[&m].is_static && self.ctx.funcs[&m].name == method.name
                })
                .collect();
            for &mdef in &matching_base {
                let sig = self.ctx.funcs[&mdef].clone();
                if let Some(mapping) = match_call_labels(&sig, arg_labels) {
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
                        return HirExpr {
                            kind: HirExprKind::Error,
                            ty: Ty::Error,
                            span,
                        };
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
                            return HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span,
                            };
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
            if !matching_base.is_empty() {
                // Before emitting mismatch, check if a trait method matches the labels
                // (e.g. `Iterable.cursor(in:)` vs `Array.cursor()`).
                let trait_hits = lookup_trait_method_on_ty(
                    self.ctx,
                    &rec_ty,
                    &method.name,
                    arg_labels,
                    &self.where_env,
                );
                if trait_hits.is_empty() {
                    emit_label_mismatch(
                        self.ctx,
                        &method.name,
                        arg_labels,
                        span,
                        arg_spans,
                        &matching_base,
                        self.bag,
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
            }
        }

        // 4. Trait methods (concrete conformance, generic parameter bound, or existential `any Trait`)
        let mut trait_hits =
            lookup_trait_method_on_ty(self.ctx, &rec_ty, &method.name, arg_labels, &self.where_env);
        if trait_hits.len() > 1 {
            let visible: Vec<_> = trait_hits
                .iter()
                .filter(|(_, td, _, _)| {
                    self.ctx.def_module(*td).is_some_and(|tm| {
                        tm == self.module_id
                            || self
                                .ctx
                                .modules
                                .get(&self.module_id)
                                .is_some_and(|m| m.imports.contains(&tm))
                    })
                })
                .cloned()
                .collect();
            if !visible.is_empty() {
                trait_hits = visible;
            }
        }
        if trait_hits.len() == 1 {
            let Some((conf_id, trait_def, mdef, mapping)) = trait_hits.into_iter().next() else {
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            };
            let is_existential = matches!(rec_ty, Ty::Existential { .. });
            if is_existential && let Some(msig) = self.ctx.funcs.get(&mdef).cloned() {
                let tname = self.ctx.def_name(trait_def);
                if !check_existential_object_safety(&msig, &tname, span, self.bag) {
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
            }
            return self.check_trait_method_call(
                Some(hrec),
                &rec_ty,
                conf_id,
                trait_def,
                mdef,
                type_args,
                args,
                &mapping,
                expected,
                is_existential,
                span,
            );
        }
        if trait_hits.len() > 1 {
            let names: Vec<String> = trait_hits
                .iter()
                .map(|(_, td, _, _)| self.ctx.def_name(*td))
                .collect();
            self.bag.emit(
                Diagnostic::error(format!(
                    "ambiguous call to trait method `{}` on `{}` (provided by traits: {})",
                    CallableKey::new(&method.name, arg_labels.to_vec()),
                    self.ctx.display_ty(&rec_ty),
                    names.join(", ")
                ))
                .with_code("E0278")
                .with_primary_label(span, "ambiguous trait method call"),
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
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
                .with_help("pass the scope explicitly: `source.cursor(in: scope)`"),
            );
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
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
            _ => None,
        };
        if let Some((trait_wk, method_wk)) = builtin_trait_method
            && satisfies_trait(self.ctx, &rec_ty, trait_wk.def_id(), &self.where_env)
        {
            let sig = self.ctx.funcs[&method_wk.def_id()].clone();
            if let Some(mapping) = match_call_labels(&sig, arg_labels) {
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

        // 8. Check if `receiver` is a struct or class with a function-typed stored field (e.g. `job.run()`)!
        match &rec_ty {
            Ty::Struct { def, args: st_args } => {
                if let Some(s) = self.ctx.structs.get(def).cloned()
                    && let Some(f) = s.fields.iter().find(|f| f.name == method.name)
                {
                    let mut subst = HashMap::new();
                    for (gp, a) in s.generics.iter().zip(st_args.iter()) {
                        subst.insert(gp.id, a.clone());
                    }
                    let fty = f.ty.substitute(&subst, None);
                    if matches!(fty, Ty::Fn { .. }) {
                        let field_expr = HirExpr {
                            kind: HirExprKind::FieldAccess {
                                receiver: Box::new(hrec),
                                field_index: f.index,
                                field_name: f.name.clone(),
                                is_class_field: false,
                                is_weak: false,
                            },
                            ty: fty,
                            span: method.span,
                        };
                        return self.check_indirect_call(field_expr, args, arg_labels, span);
                    }
                }
            }
            Ty::Class { def, args: cl_args } => {
                if let Some(c) = self.ctx.classes.get(def).cloned()
                    && let Some(f) = c.fields.iter().find(|f| f.name == method.name)
                {
                    let mut subst = HashMap::new();
                    for (gp, a) in c.generics.iter().zip(cl_args.iter()) {
                        subst.insert(gp.id, a.clone());
                    }
                    let fty = f.ty.substitute(&subst, None);
                    if matches!(fty, Ty::Fn { .. }) {
                        let field_expr = HirExpr {
                            kind: HirExprKind::FieldAccess {
                                receiver: Box::new(hrec),
                                field_index: f.index,
                                field_name: f.name.clone(),
                                is_class_field: true,
                                is_weak: f.is_weak,
                            },
                            ty: fty,
                            span: method.span,
                        };
                        return self.check_indirect_call(field_expr, args, arg_labels, span);
                    }
                }
            }
            _ => {}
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
                            return HirExpr {
                                kind: HirExprKind::Error,
                                ty: Ty::Error,
                                span,
                            };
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
        HirExpr {
            kind: HirExprKind::Error,
            ty: Ty::Error,
            span,
        }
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
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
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
            return HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            };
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            };
            let Some(finfo) = s.fields.iter().find(|f| f.name == *lname) else {
                self.bag.emit(
                    Diagnostic::error(format!("struct `{}` has no stored field `{lname}`", s.name))
                        .with_code("E0341")
                        .with_primary_label(arg_spans[i], "unknown field label in `copy`"),
                );
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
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
                return HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                };
            }
            if let Some(prev) = last_idx {
                if finfo.index == prev {
                    self.bag.emit(
                        Diagnostic::error(format!("duplicate field label `{lname}:` in `copy`"))
                            .with_code("E0236")
                            .with_primary_label(arg_spans[i], "repeated field label"),
                    );
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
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
                    return HirExpr {
                        kind: HirExprKind::Error,
                        ty: Ty::Error,
                        span,
                    };
                }
            }
            last_idx = Some(finfo.index);
            supplied_fields.push(finfo.index);
            let fty = finfo.ty.substitute(&subst, None);
            let ha = self.check_expr(&arg.value, Some(&fty));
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
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&mdef].clone();
        let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();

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
            CallTarget::Direct {
                def_id: mdef,
                type_args: vec![],
            },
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
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&fdef].clone();
        let mut subst: HashMap<TypeParamId, Ty> = HashMap::new();
        let rec_ty = hrec
            .as_ref()
            .map(|r| self.where_env.normalize(self.ctx, &r.ty));

        // Seed owner type generic params from receiver!
        if let Some(rty) = &rec_ty {
            match rty {
                Ty::Struct { def, args: rargs } => {
                    if let Some(s) = self.ctx.structs.get(def) {
                        for (gp, a) in s.generics.iter().zip(rargs.iter()) {
                            subst.insert(gp.id, a.clone());
                        }
                    }
                }
                Ty::Class { def, args: rargs } => {
                    if let Some(c) = self.ctx.classes.get(def) {
                        for (gp, a) in c.generics.iter().zip(rargs.iter()) {
                            subst.insert(gp.id, a.clone());
                        }
                    }
                }
                Ty::Opaque { def, args: rargs } => {
                    if let Some(o) = self.ctx.opaques.get(def) {
                        for (gp, a) in o.generics.iter().zip(rargs.iter()) {
                            subst.insert(gp.id, a.clone());
                        }
                    }
                }
                _ => {}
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
            CallTarget::Direct {
                def_id: fdef,
                type_args: vec![],
            }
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
        expected: Option<&Ty>,
        is_existential: bool,
        span: Span,
    ) -> HirExpr {
        let sig = self.ctx.funcs[&mdef].clone();
        let target = if is_existential {
            let slot = self
                .ctx
                .traits
                .get(&trait_def)
                .and_then(|t| t.methods.iter().position(|&m| m == mdef))
                .unwrap_or(0);
            CallTarget::ExistentialWitness {
                trait_def,
                method_def: mdef,
                witness_slot: slot,
            }
        } else if let Some(cid) = conf_id {
            CallTarget::TraitConformance {
                conformance: cid,
                trait_def,
                method_def: mdef,
                type_args: vec![],
            }
        } else {
            CallTarget::GenericTrait {
                trait_def,
                method_def: mdef,
                type_args: vec![],
            }
        };
        self.check_call_with_sig(
            sig,
            hrec,
            Some(rec_ty),
            target,
            HashMap::new(),
            type_args,
            args,
            param_mapping,
            expected,
            span,
        )
    }

    fn const_value_to_hir_expr(cv: &crate::hir::ConstValue, ty: Ty, span: Span) -> HirExpr {
        use crate::hir::ConstValue;
        let kind = match cv {
            ConstValue::Void => HirExprKind::Tuple(vec![]),
            ConstValue::Bool(b) => HirExprKind::BoolLit(*b),
            ConstValue::Int { kind, value } => HirExprKind::IntLit {
                value: *value,
                kind: *kind,
            },
            ConstValue::FloatBits(bits) => HirExprKind::FloatLit(f64::from_bits(*bits)),
            ConstValue::String(s) => HirExprKind::StringLit(s.clone()),
            ConstValue::Nil => HirExprKind::NilLit,
            ConstValue::Tuple(items) => {
                let elem_tys = match &ty {
                    Ty::Tuple(fields) => fields.iter().map(|f| f.ty.clone()).collect::<Vec<_>>(),
                    _ => vec![Ty::Void; items.len()],
                };
                HirExprKind::Tuple(
                    items
                        .iter()
                        .enumerate()
                        .map(|(i, item)| {
                            Self::const_value_to_hir_expr(
                                item,
                                elem_tys.get(i).cloned().unwrap_or(Ty::Void),
                                span,
                            )
                        })
                        .collect(),
                )
            }
            _ => HirExprKind::Error,
        };
        HirExpr { kind, ty, span }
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
        expected: Option<&Ty>,
        span: Span,
    ) -> HirExpr {
        // 1. Seed explicit generic arguments.
        for (gp, a) in sig.generics.iter().zip(explicit_type_args.iter()) {
            subst.insert(gp.id, a.clone());
        }

        // 2. Seed generic parameters from expected return type (crucial for
        // `scope.serve(first) { .ok(ProfileCache()) }?` and `let x: SettingsInput = json.decode(text)?`!).
        if let Some(exp) = expected {
            self.unify_into_subst(&sig.ret_ty, exp, &mut subst);
        }

        // 3. Check non-closure arguments first so their types refine generic parameters
        // before checking trailing closures (`guide/src/functions-and-closures.md#multiple-trailing-closures`)!
        let mut checked_args: Vec<Option<HirExpr>> = vec![None; args.len()];
        for (ai, &pi) in param_mapping.iter().enumerate() {
            if matches!(args[ai].value.kind, ExprKind::Closure { .. }) {
                continue;
            }
            let raw_pty = &sig.params[pi].ty;
            let expected_pty = raw_pty.substitute(&subst, self_ty);
            let exp_arg = if sig.params[pi].is_variadic {
                match expected_pty {
                    Ty::Array(inner) => Some(*inner),
                    other => Some(other),
                }
            } else if !expected_pty.contains_infer()
                && !mentions_unbound_param(&expected_pty, &sig.generics)
            {
                Some(expected_pty.clone())
            } else {
                None
            };
            let ha = self.check_expr(&args[ai].value, exp_arg.as_ref());
            if sig.params[pi].is_variadic {
                if let Ty::Array(elem_pat) = raw_pty {
                    self.unify_into_subst(elem_pat, &ha.ty, &mut subst);
                }
            } else {
                self.unify_into_subst(raw_pty, &ha.ty, &mut subst);
            }
            checked_args[ai] = Some(ha);
        }

        // 4. Now check closure arguments with refined parameter/return expectations!
        for (ai, &pi) in param_mapping.iter().enumerate() {
            if checked_args[ai].is_some() {
                continue;
            }
            let raw_pty = &sig.params[pi].ty;
            let mut closure_subst = subst.clone();
            for gp in &sig.generics {
                closure_subst
                    .entry(gp.id)
                    .or_insert_with(|| self.fresh_infer());
            }
            let expected_pty = raw_pty.substitute(&closure_subst, self_ty);
            let ha = self.check_expr(&args[ai].value, Some(&expected_pty));
            self.unify_into_subst(raw_pty, &ha.ty, &mut subst);
            checked_args[ai] = Some(ha);
        }

        // 5. Validate all argument types against final substituted parameter types!
        let mut hargs = Vec::with_capacity(args.len());
        for (ai, &pi) in param_mapping.iter().enumerate() {
            let ha = checked_args[ai].take().unwrap_or_else(|| HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span: args.get(ai).map_or(span, |a| a.span),
            });
            let raw_pty = &sig.params[pi].ty;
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
                if !mentions_unbound_param(&expected_elem, &sig.generics) {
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

        // 5b. Materialize omitted middle/trailing default parameters in parameter order
        //     for non-variadic user/stdlib functions so middle defaults never shift
        //     later arguments' parameter slots during MIR lowering.
        let is_non_builtin_direct = match &target {
            CallTarget::Direct { def_id, .. } => WellKnown::from_def_id(*def_id).is_none(),
            _ => false,
        };
        if is_non_builtin_direct
            && hargs.len() < sig.params.len()
            && !sig.params.last().is_some_and(|p| p.is_variadic)
        {
            let mut full_hargs: Vec<Option<HirExpr>> = vec![None; sig.params.len()];
            for (ha, &pi) in hargs.into_iter().zip(param_mapping.iter()) {
                if pi < full_hargs.len() {
                    full_hargs[pi] = Some(ha);
                }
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
                    let default_hir = if let Some(dexpr) = &p.default_expr {
                        self.check_expr(dexpr, Some(&pty))
                    } else if let Some(cv) = &p.default_const {
                        Self::const_value_to_hir_expr(cv, pty, span)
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

        // 6. Verify every generic parameter of `sig` was resolved (catching unannotated
        // `let ready = scope.serve(owner) { .ok(ProfileCache()) }`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`)!
        let mut resolved_targs = Vec::with_capacity(sig.generics.len());
        for gp in &sig.generics {
            let bound_ty = subst.get(&gp.id).cloned();
            match bound_ty {
                None | Some(Ty::Infer(_)) => {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot infer generic type parameter `{}` in call to `{}`",
                            gp.name, sig.callable_key
                        ))
                        .with_code("E0367")
                        .with_primary_label(
                            span,
                            format!(
                                "type parameter `{}` is ambiguous; add a type annotation or pass a typed factory",
                                gp.name
                            ),
                        ),
                    );
                    resolved_targs.push(Ty::Error);
                }
                Some(Ty::Param { id, .. }) if id == gp.id => {
                    self.bag.emit(
                        Diagnostic::error(format!(
                            "cannot infer generic type parameter `{}` in call to `{}`",
                            gp.name, sig.callable_key
                        ))
                        .with_code("E0367")
                        .with_primary_label(
                            span,
                            format!(
                                "type parameter `{}` is ambiguous; add a type annotation or pass a typed factory",
                                gp.name
                            ),
                        ),
                    );
                    resolved_targs.push(Ty::Error);
                }
                Some(ty) => {
                    // Check inline trait bounds (`T: Scored`, `T: Send`, `E: Send`, `R: Send`, etc.)!
                    for &req_trait in &gp.bounds {
                        if !ty.is_error()
                            && !satisfies_trait(self.ctx, &ty, req_trait, &self.where_env)
                        {
                            let extra_note = if req_trait == WellKnown::Send.def_id() {
                                self.explain_non_send(&ty)
                            } else {
                                None
                            };
                            let mut diag = Diagnostic::error(format!(
                                "type `{}` does not satisfy required bound `{}` for parameter `{}` of `{}`",
                                self.ctx.display_ty(&ty),
                                self.ctx.def_name(req_trait),
                                gp.name,
                                sig.callable_key
                            ))
                            .with_code("E0368")
                            .with_primary_label(
                                span,
                                format!(
                                    "`{}` does not conform to `{}`",
                                    self.ctx.display_ty(&ty),
                                    self.ctx.def_name(req_trait)
                                ),
                            );
                            if let Some(note) = extra_note {
                                diag = diag.with_note(note);
                            }
                            self.bag.emit(diag);
                        }
                    }
                    resolved_targs.push(ty);
                }
            }
        }

        // 7. Verify all trailing `where` predicates of `sig` (`C.Item == D.Input`, `C.Item: Send`, `C.Item == Int`)!
        for pred in &sig.where_predicates {
            match pred {
                crate::hir::HirWherePredicate::Equal { lhs, rhs } => {
                    let nl = self
                        .where_env
                        .normalize(self.ctx, &lhs.substitute(&subst, self_ty));
                    let nr = self
                        .where_env
                        .normalize(self.ctx, &rhs.substitute(&subst, self_ty));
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
                        .normalize(self.ctx, &ty.substitute(&subst, self_ty));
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

        // Attach resolved type args to `CallTarget`.
        match &mut target {
            CallTarget::Direct { type_args, .. }
            | CallTarget::TraitConformance { type_args, .. }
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

    fn check_indirect_call(
        &mut self,
        fn_expr: HirExpr,
        args: &[CallArg],
        arg_labels: &[Option<String>],
        span: Span,
    ) -> HirExpr {
        let fn_ty = self.where_env.normalize(self.ctx, &fn_expr.ty);
        match fn_ty {
            Ty::Fn { params, ret, .. } => {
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
                    let ha = self.check_expr(&a.value, exp);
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
            Ty::Error => HirExpr {
                kind: HirExprKind::Error,
                ty: Ty::Error,
                span,
            },
            other => {
                self.bag.emit(
                    Diagnostic::error(format!(
                        "cannot call value of non-function type `{}`",
                        self.ctx.display_ty(&other)
                    ))
                    .with_code("E0359")
                    .with_primary_label(span, "not callable"),
                );
                HirExpr {
                    kind: HirExprKind::Error,
                    ty: Ty::Error,
                    span,
                }
            }
        }
    }

    fn unify_into_subst(&self, pat: &Ty, actual: &Ty, subst: &mut HashMap<TypeParamId, Ty>) {
        if actual.is_error() || matches!(actual, Ty::Infer(_)) {
            return;
        }
        match (pat, actual) {
            (Ty::Param { id, .. }, Ty::Param { id: aid, .. }) if id == aid => {}
            (Ty::Param { id, .. }, act) => {
                subst.entry(*id).or_insert_with(|| act.clone());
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
            let all_traits = traits
                .iter()
                .all(|&t| satisfies_trait(self.ctx, &na, t, &self.where_env));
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

        self.bag.emit(
            Diagnostic::error(format!(
                "type mismatch in {context}: expected `{}`, found `{}`",
                self.ctx.display_ty(&ne),
                self.ctx.display_ty(&na)
            ))
            .with_code("E0371")
            .with_primary_label(
                span,
                format!(
                    "expected `{}`, found `{}`",
                    self.ctx.display_ty(&ne),
                    self.ctx.display_ty(&na)
                ),
            ),
        );
    }

    fn explain_non_send(&self, ty: &Ty) -> Option<String> {
        match ty {
            Ty::Fn { .. } => Some(
                "function types admit mutable captures and do not conform to `Send` at the type level"
                    .to_string(),
            ),
            Ty::Class { def, .. } => Some(format!(
                "class `{}` is task-local and cannot be shared across tasks",
                self.ctx.def_name(*def)
            )),
            Ty::Struct { def, .. } => {
                if let Some(s) = self.ctx.structs.get(def) {
                    for f in &s.fields {
                        if matches!(f.ty, Ty::Fn { .. }) {
                            return Some(format!(
                                "struct `{}` has unrestricted function field `{}: {}`, preventing derived `Send`",
                                s.name,
                                f.name,
                                self.ctx.display_ty(&f.ty)
                            ));
                        }
                        if matches!(f.ty, Ty::Class { .. }) {
                            return Some(format!(
                                "struct `{}` contains task-local class field `{}: {}`",
                                s.name,
                                f.name,
                                self.ctx.display_ty(&f.ty)
                            ));
                        }
                    }
                }
                None
            }
            _ => None,
        }
    }
}

fn flatten_optional_chain(member_ty: Ty) -> (Ty, bool) {
    match member_ty {
        Ty::Optional(_) => (member_ty, true),
        Ty::Error => (Ty::Error, false),
        other => (Ty::optional(other), false),
    }
}

fn mentions_unbound_param(ty: &Ty, generics: &[crate::hir::HirGenericParam]) -> bool {
    if generics.is_empty() {
        return false;
    }
    match ty {
        Ty::Param { id, .. } => generics.iter().any(|g| g.id == *id),
        Ty::Optional(i) | Ty::Array(i) | Ty::Set(i) => mentions_unbound_param(i, generics),
        Ty::Dict(k, v) => {
            mentions_unbound_param(k, generics) || mentions_unbound_param(v, generics)
        }
        Ty::Result { ok, err } => {
            mentions_unbound_param(ok, generics) || mentions_unbound_param(err, generics)
        }
        Ty::Tuple(fs) => fs.iter().any(|f| mentions_unbound_param(&f.ty, generics)),
        Ty::Struct { args, .. }
        | Ty::Class { args, .. }
        | Ty::Enum { args, .. }
        | Ty::Opaque { args, .. } => args.iter().any(|a| mentions_unbound_param(a, generics)),
        Ty::Fn { params, ret, .. } => {
            params.iter().any(|p| mentions_unbound_param(p, generics))
                || mentions_unbound_param(ret, generics)
        }
        Ty::AssocProj { base, .. } => mentions_unbound_param(base, generics),
        _ => false,
    }
}

fn find_first_return_ty(blk: &HirBlock) -> Option<Ty> {
    for stmt in &blk.stmts {
        match &stmt.kind {
            HirStmtKind::Return(Some(e)) => return Some(e.ty.clone()),
            HirStmtKind::Return(None) => return Some(Ty::Void),
            HirStmtKind::Guard { else_body, .. } => {
                if let Some(t) = find_first_return_ty(else_body) {
                    return Some(t);
                }
            }
            HirStmtKind::Expr(e) => {
                if let HirExprKind::If {
                    then_branch,
                    else_branch,
                    ..
                } = &e.kind
                {
                    if let Some(t) = find_first_return_ty(then_branch) {
                        return Some(t);
                    }
                    if let Some(eb) = else_branch
                        && let HirExprKind::Block(b) = &eb.kind
                        && let Some(t) = find_first_return_ty(b)
                    {
                        return Some(t);
                    }
                }
            }
            _ => {}
        }
    }
    None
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
