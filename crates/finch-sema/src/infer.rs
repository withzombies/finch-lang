//! Bidirectional type inference, constant expression evaluator, expression/statement
//! checking, and HIR construction (`guide/src/basics.md`, `guide/src/enums-and-matching.md`, `guide/src/error-handling.md`,
//! `guide/src/structs-and-classes.md`, `guide/src/stdlib/streams.md#the-pull-model-iterablecursorin`, `guide/src/actors-locks-and-cleanup.md#module-level-state-rules`).

use std::collections::{BTreeSet, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, Suggestion, codes};
use finch_syntax::ast::{
    self, AssignOp, AssignTarget, BinaryOp, Block, CallArg, Expr, ExprKind, IfCondition,
    OptionalMember, PatLiteral, Pattern, SelectorLabel, Stmt, StmtKind, TypeExpr,
};

use crate::assoc::WhereEnv;
use crate::collect::{
    ELEMENT_PARAM, FuncSig, FunctionBodies, Reported, SemaContext, TypeLookup, TypeParams,
    TypeScope, VALUE_PARAM, resolve_type_expr,
};
use crate::definite_init::check_function_definite_init;
use crate::exhaustiveness::check_irrefutable_pattern;
use crate::hints::{self, WithHint};
use crate::hir::{
    CallNames, CallTarget, CaptureMode, FuncKind, HirAssignTarget, HirBlock, HirClosureCapture,
    HirCondition, HirExpr, HirExprKind, HirFunction, HirGenericParam, HirLocal, HirParam,
    HirPatLiteral, HirPattern, HirPatternKind, HirStmt, HirStmtKind, HirWherePredicate,
    bind_generics,
};
use crate::ids::{
    CallableKey, ClosureId, DefId, LocalId, ModuleId, PackageId, TypeParamId, WellKnown,
};
use crate::resolve::{emit_label_mismatch, match_call_arguments, resolve_selector_in_list};
use crate::traits::{
    TraitMethod, builtin_iterable_item, check_existential_object_safety, find_conformance,
    lookup_trait_method_on_ty, satisfies_trait,
};
use crate::ty::{BuiltinOwner, IntKind, TupleFieldTy, Ty};
use crate::visit::mutable::{visit_block, visit_expr};
use crate::visit::statement_diverges;
use methods::{array_operand_error, supports_operator};
use results::CallContext;

mod assignability;
mod assignment;
mod calls;
mod checks;
mod closures;
mod conditions;
mod constants;
mod constructors;
mod enum_cases;
mod expr;
mod function_values;
mod handles;
mod literals;
mod making;
mod members;
mod methods;
mod modules;
mod operators;
mod or_patterns;
mod patterns;
pub(crate) mod properties;
mod results;
mod rewriting;
mod signatures;
mod static_calls;
mod static_constants;
mod stmt;
mod subscripts;
mod updating;
mod wrapping;

#[cfg(any(kani, feature = "kani-check"))]
pub(crate) use constants::saturation;
pub(crate) use constants::{Cause, constant_integer};
pub use modules::check_all_bodies;
pub(crate) use results::enum_type;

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

impl<'a> MemberCall<'a> {
    /// The call once a form with these labels is chosen.
    fn resolved(self, receiver: Option<HirExpr>, param_mapping: &'a [usize]) -> ResolvedCall<'a> {
        ResolvedCall {
            receiver,
            type_args: self.type_args,
            args: self.args,
            param_mapping,
            expected: CallContext::Direct(self.expected),
            span: self.span,
        }
    }
}

/// A call whose declaration is known, with the parameter of each argument.
struct ResolvedCall<'a> {
    receiver: Option<HirExpr>,
    type_args: &'a [Ty],
    args: &'a [CallArg],
    param_mapping: &'a [usize],
    expected: CallContext<'a>,
    span: Span,
}

impl<'a> ResolvedCall<'a> {
    /// The same call as a link of an optional chain or as a whole.
    fn within(self, expected: CallContext<'a>) -> Self {
        Self { expected, ..self }
    }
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

/// Keep type-qualified integer bounds distinct from contextual integer literals.
/// A local or module value called `Int` can still have an ordinary `max` field.
fn bare_integer_type(ctx: &mut SemaContext, mid: ModuleId, receiver: &Expr) -> Option<IntKind> {
    let ExprKind::Ident(ident) = &receiver.kind else {
        return None;
    };
    let scope = ctx.modules.get(&mid)?;
    let name = &ident.name;
    if scope.values.contains_key(name) || scope.imported_names.contains_key(name) {
        return None;
    }
    if let Some(id) = scope.types.get(name) {
        return ctx.integer_alias(*id);
    }
    if let Some(kind) = IntKind::from_name(name) {
        return Some(kind);
    }
    let id = ctx.lookup_imported_std_type(mid, name).ok()??;
    let kind = ctx.integer_alias(id)?;
    ctx.note_imported_type(mid, id, receiver.span);
    Some(kind)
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
            has_default: p.has_default(),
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
    let mut body = bodies.get(sig.def_id).map(|blk| {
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
        checker.rewrite(&sig, blk, &mut checked);
        checker.expand_subscripts(|expand| {
            written = Some(checked.clone());
            visit_block(&mut checked, expand);
        });
        checked
    });
    let packed = checker.ctx.modules.get(&sig.module_id);
    if let Some(symbol) = packed.and_then(|module| module.packed_files.as_deref()) {
        body = crate::packed_files::root_body(checker.ctx, &sig, symbol);
        if body.is_none() {
            checker.bag.emit(
                Diagnostic::error("the module `fs` cannot open the files of `[files]`")
                    .with_primary_label(sig.span, "this needs a private function of `fs`"),
            );
        }
    }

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
                .with_code(codes::E0416)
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
                    .with_code(codes::E0415)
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

    /// Add a local that no source declares.
    fn add_temporary(&mut self, name: &str, ty: Ty, span: Span) -> LocalId {
        let id = self.add_local(name, ty, span);
        self.locals[id.index()].is_temporary = true;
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
                    let mode = if is_mutated {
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
