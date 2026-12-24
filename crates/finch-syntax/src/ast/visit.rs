//! Immutable AST visitor trait and default recursive traversal walkers.

use super::{
    AssignTarget, Block, ClassDecl, Decl, DeclKind, Expr, ExprKind, FuncDecl, GenericParam,
    IfCondition, ImplItem, ModuleLetDecl, Param, Path, Pattern, PatternKind, SourceFile, Stmt,
    StmtKind, StructDecl, TraitBound, TypeExpr, TypeKind, WhereClause, WherePredicate,
};

/// Immutable AST visitor with default recursive traversal via `walk_*` functions.
pub trait Visitor<'ast>: Sized {
    fn visit_source_file(&mut self, file: &'ast SourceFile) {
        walk_source_file(self, file);
    }

    fn visit_decl(&mut self, decl: &'ast Decl) {
        walk_decl(self, decl);
    }

    fn visit_func_decl(&mut self, func: &'ast FuncDecl) {
        walk_func_decl(self, func);
    }

    fn visit_block(&mut self, block: &'ast Block) {
        walk_block(self, block);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        walk_expr(self, expr);
    }

    fn visit_pattern(&mut self, pat: &'ast Pattern) {
        walk_pattern(self, pat);
    }

    fn visit_condition(&mut self, condition: &'ast IfCondition) {
        walk_condition(self, condition);
    }

    fn visit_type(&mut self, ty: &'ast TypeExpr) {
        walk_type(self, ty);
    }

    /// The name of a trait in a bound, an `impl` or a type header.
    fn visit_trait_name(&mut self, _path: &'ast Path) {}
}

pub fn walk_source_file<'ast, V: Visitor<'ast>>(v: &mut V, file: &'ast SourceFile) {
    for decl in &file.decls {
        v.visit_decl(decl);
    }
}

pub fn walk_decl<'ast, V: Visitor<'ast>>(v: &mut V, decl: &'ast Decl) {
    match &decl.kind {
        DeclKind::Import(_) | DeclKind::Error => {}
        DeclKind::Func(f) => v.visit_func_decl(f),
        DeclKind::Struct(StructDecl {
            generics,
            synthesized_traits,
            where_clause,
            fields,
            computed_props,
            ..
        })
        | DeclKind::Class(ClassDecl {
            generics,
            synthesized_traits,
            where_clause,
            fields,
            computed_props,
            ..
        }) => {
            walk_type_header(v, generics, synthesized_traits, where_clause.as_ref());
            for f in fields {
                v.visit_type(&f.ty);
                if let Some(d) = &f.default {
                    v.visit_expr(d);
                }
            }
            for p in computed_props {
                v.visit_type(&p.ty);
                v.visit_block(&p.body);
            }
        }
        DeclKind::Enum(e) => {
            walk_type_header(
                v,
                &e.generics,
                &e.synthesized_traits,
                e.where_clause.as_ref(),
            );
            for case in &e.cases {
                for ty in &case.payload {
                    v.visit_type(ty);
                }
                for default in case.defaults.iter().flatten() {
                    v.visit_expr(default);
                }
            }
        }
        DeclKind::Trait(t) => {
            walk_generics(v, &t.generics);
            for b in &t.supertraits {
                walk_trait_bound(v, b);
            }
            if let Some(wc) = &t.where_clause {
                walk_where_clause(v, wc);
            }
            for assoc in &t.assoc_types {
                for b in &assoc.bounds {
                    walk_trait_bound(v, b);
                }
            }
            for m in &t.methods {
                v.visit_func_decl(m);
            }
        }
        DeclKind::Impl(imp) => {
            walk_generics(v, &imp.generics);
            if let Some(tr) = &imp.trait_ref {
                walk_trait_bound(v, tr);
            }
            v.visit_type(&imp.target_ty);
            if let Some(wc) = &imp.where_clause {
                walk_where_clause(v, wc);
            }
            for item in &imp.items {
                match item {
                    ImplItem::Init(init) => {
                        walk_params(v, &init.params);
                        if let Some(wc) = &init.where_clause {
                            walk_where_clause(v, wc);
                        }
                        v.visit_block(&init.body);
                    }
                    ImplItem::Method(m) => v.visit_func_decl(m),
                    ImplItem::Constant(binding) => walk_constant(v, binding),
                }
            }
        }
        DeclKind::TypeAlias(ta) => {
            walk_generics(v, &ta.generics);
            v.visit_type(&ta.target);
        }
        DeclKind::ModuleLet(ml) => walk_constant(v, ml),
    }
}

fn walk_constant<'ast, V: Visitor<'ast>>(v: &mut V, binding: &'ast ModuleLetDecl) {
    if let Some(ty) = &binding.ty {
        v.visit_type(ty);
    }
    v.visit_expr(&binding.init);
}

/// Visit the code that a declaration runs, but not its signature, defaults
/// or test arguments.
pub fn walk_bodies<'ast, V: Visitor<'ast>>(v: &mut V, decl: &'ast Decl) {
    let function = |v: &mut V, func: &'ast FuncDecl| {
        if let Some(body) = &func.body {
            v.visit_block(body);
        }
    };
    match &decl.kind {
        DeclKind::Func(func) => function(v, func),
        DeclKind::Struct(StructDecl { computed_props, .. })
        | DeclKind::Class(ClassDecl { computed_props, .. }) => {
            for property in computed_props {
                v.visit_block(&property.body);
            }
        }
        DeclKind::Trait(t) => {
            for method in &t.methods {
                function(v, method);
            }
        }
        DeclKind::Impl(imp) => {
            for item in &imp.items {
                match item {
                    ImplItem::Init(init) => v.visit_block(&init.body),
                    ImplItem::Method(method) => function(v, method),
                    ImplItem::Constant(binding) => v.visit_expr(&binding.init),
                }
            }
        }
        DeclKind::ModuleLet(m) => v.visit_expr(&m.init),
        DeclKind::Import(_) | DeclKind::Enum(_) | DeclKind::TypeAlias(_) | DeclKind::Error => {}
    }
}

pub fn walk_func_decl<'ast, V: Visitor<'ast>>(v: &mut V, func: &'ast FuncDecl) {
    for row in &func.test_cases {
        for arg in &row.arguments {
            v.visit_expr(arg);
        }
    }
    walk_generics(v, &func.generics);
    walk_params(v, &func.params);
    if let Some(ret) = &func.ret_ty {
        v.visit_type(ret);
    }
    if let Some(wc) = &func.where_clause {
        walk_where_clause(v, wc);
    }
    if let Some(body) = &func.body {
        v.visit_block(body);
    }
}

fn walk_type_header<'ast, V: Visitor<'ast>>(
    v: &mut V,
    generics: &'ast [GenericParam],
    traits: &'ast [Path],
    where_clause: Option<&'ast WhereClause>,
) {
    walk_generics(v, generics);
    for path in traits {
        v.visit_trait_name(path);
    }
    if let Some(wc) = where_clause {
        walk_where_clause(v, wc);
    }
}

fn walk_generics<'ast, V: Visitor<'ast>>(v: &mut V, generics: &'ast [GenericParam]) {
    for g in generics {
        for b in &g.bounds {
            walk_trait_bound(v, b);
        }
    }
}

fn walk_trait_bound<'ast, V: Visitor<'ast>>(v: &mut V, bound: &'ast TraitBound) {
    v.visit_trait_name(&bound.path);
    for arg in &bound.args {
        v.visit_type(arg);
    }
}

fn walk_where_clause<'ast, V: Visitor<'ast>>(v: &mut V, wc: &'ast WhereClause) {
    for pred in &wc.predicates {
        match pred {
            WherePredicate::Equal { lhs, rhs, .. } => {
                v.visit_type(lhs);
                v.visit_type(rhs);
            }
            WherePredicate::Bound { ty, bounds, .. } => {
                v.visit_type(ty);
                for b in bounds {
                    walk_trait_bound(v, b);
                }
            }
        }
    }
}

fn walk_params<'ast, V: Visitor<'ast>>(v: &mut V, params: &'ast [Param]) {
    for p in params {
        v.visit_type(&p.ty);
        if let Some(d) = &p.default {
            v.visit_expr(d);
        }
    }
}

pub fn walk_block<'ast, V: Visitor<'ast>>(v: &mut V, block: &'ast Block) {
    for stmt in &block.stmts {
        v.visit_stmt(stmt);
    }
}

pub fn walk_conditions<'ast, V: Visitor<'ast>>(v: &mut V, conds: &'ast [IfCondition]) {
    for cond in conds {
        v.visit_condition(cond);
    }
}

pub fn walk_condition<'ast, V: Visitor<'ast>>(v: &mut V, cond: &'ast IfCondition) {
    match cond {
        IfCondition::Expr(e) => v.visit_expr(e),
        IfCondition::Let {
            pattern, ty, value, ..
        } => {
            v.visit_pattern(pattern);
            if let Some(t) = ty {
                v.visit_type(t);
            }
            if let Some(e) = value {
                v.visit_expr(e);
            }
        }
        IfCondition::Case { pattern, value, .. } => {
            v.visit_pattern(pattern);
            v.visit_expr(value);
        }
    }
}

fn walk_assign_target<'ast, V: Visitor<'ast>>(v: &mut V, target: &'ast AssignTarget) {
    match target {
        AssignTarget::Place(e) => v.visit_expr(e),
        AssignTarget::Wildcard(_) => {}
        AssignTarget::Tuple { elems, .. } => {
            for e in elems {
                walk_assign_target(v, e);
            }
        }
    }
}

pub fn walk_stmt<'ast, V: Visitor<'ast>>(v: &mut V, stmt: &'ast Stmt) {
    match &stmt.kind {
        StmtKind::Let { pattern, ty, init } | StmtKind::Var { pattern, ty, init } => {
            v.visit_pattern(pattern);
            if let Some(t) = ty {
                v.visit_type(t);
            }
            if let Some(e) = init {
                v.visit_expr(e);
            }
        }
        StmtKind::ParLet { ty, init, .. } => {
            if let Some(t) = ty {
                v.visit_type(t);
            }
            v.visit_expr(init);
        }
        StmtKind::Assign { target, value, .. } => {
            walk_assign_target(v, target);
            v.visit_expr(value);
        }
        StmtKind::Return(Some(e)) => v.visit_expr(e),
        StmtKind::Return(None) | StmtKind::Break | StmtKind::Continue | StmtKind::Error => {}
        StmtKind::Guard {
            conditions,
            else_body,
        } => {
            walk_conditions(v, conditions);
            v.visit_block(else_body);
        }
        StmtKind::While { conditions, body } => {
            walk_conditions(v, conditions);
            v.visit_block(body);
        }
        StmtKind::For {
            pattern,
            iterable,
            body,
        } => {
            v.visit_pattern(pattern);
            v.visit_expr(iterable);
            v.visit_block(body);
        }
        StmtKind::Decl(d) => v.visit_decl(d),
        StmtKind::Expr { expr, .. } => v.visit_expr(expr),
    }
}

pub fn walk_expr<'ast, V: Visitor<'ast>>(v: &mut V, expr: &'ast Expr) {
    match &expr.kind {
        ExprKind::IntLit { .. }
        | ExprKind::FloatLit { .. }
        | ExprKind::BoolLit(_)
        | ExprKind::NilLit
        | ExprKind::StringLit(_)
        | ExprKind::Ident(_)
        | ExprKind::SelfVal
        | ExprKind::SelfType
        | ExprKind::Wildcard
        | ExprKind::ImplicitMember(_)
        | ExprKind::Error => {}
        ExprKind::InterpolatedString(parts) => {
            for p in parts {
                for e in p.expressions() {
                    v.visit_expr(e);
                }
            }
        }
        ExprKind::Grouped(inner) | ExprKind::Propagate(inner) | ExprKind::ForceUnwrap(inner) => {
            v.visit_expr(inner)
        }
        ExprKind::Tuple(elems) => {
            for elem in elems {
                v.visit_expr(&elem.value);
            }
        }
        ExprKind::ArrayLit(elems) => {
            for elem in elems {
                v.visit_expr(elem);
            }
        }
        ExprKind::DictLit(entries) => {
            for (k, val) in entries {
                v.visit_expr(k);
                v.visit_expr(val);
            }
        }
        ExprKind::Unary { operand, .. } => v.visit_expr(operand),
        ExprKind::Binary { lhs, rhs, .. } => {
            v.visit_expr(lhs);
            v.visit_expr(rhs);
        }
        ExprKind::FieldAccess { receiver, .. }
        | ExprKind::TupleIndex { receiver, .. }
        | ExprKind::OptionalChain { receiver, .. } => v.visit_expr(receiver),
        ExprKind::TypeApply { target, type_args } => {
            v.visit_expr(target);
            for ty in type_args {
                v.visit_type(ty);
            }
        }
        ExprKind::Call {
            callee,
            type_args,
            args,
        } => {
            v.visit_expr(callee);
            for ty in type_args {
                v.visit_type(ty);
            }
            for arg in args {
                v.visit_expr(&arg.value);
            }
        }
        ExprKind::MethodSelector { receiver, .. } => {
            if let Some(r) = receiver {
                v.visit_expr(r);
            }
        }
        ExprKind::Index { receiver, index } => {
            v.visit_expr(receiver);
            v.visit_expr(index);
        }
        ExprKind::Closure {
            params,
            ret_ty,
            body,
        } => {
            for p in params {
                if let Some(ty) = &p.ty {
                    v.visit_type(ty);
                }
            }
            if let Some(ret) = ret_ty {
                v.visit_type(ret);
            }
            v.visit_block(body);
        }
        ExprKind::Block(b) => v.visit_block(b),
        ExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            walk_conditions(v, conditions);
            v.visit_block(then_branch);
            if let Some(e) = else_branch {
                v.visit_expr(e);
            }
        }
        ExprKind::Match { subject, arms } => {
            v.visit_expr(subject);
            for arm in arms {
                v.visit_pattern(&arm.pattern);
                if let Some(g) = &arm.guard {
                    v.visit_expr(g);
                }
                v.visit_expr(&arm.body);
            }
        }
        ExprKind::Expect { expr, .. } => v.visit_expr(expr),
    }
}

pub fn walk_pattern<'ast, V: Visitor<'ast>>(v: &mut V, pat: &'ast Pattern) {
    match &pat.kind {
        PatternKind::Wildcard
        | PatternKind::Binding { .. }
        | PatternKind::Literal(_)
        | PatternKind::Error => {}
        PatternKind::Tuple(elems) | PatternKind::Or(elems) => {
            for p in elems {
                v.visit_pattern(p);
            }
        }
        PatternKind::EnumCase { args, .. } => {
            for p in args {
                v.visit_pattern(p);
            }
        }
    }
}

pub fn walk_type<'ast, V: Visitor<'ast>>(v: &mut V, ty: &'ast TypeExpr) {
    match &ty.kind {
        TypeKind::Path { segments } => {
            for seg in segments {
                for arg in &seg.args {
                    v.visit_type(arg);
                }
            }
        }
        TypeKind::Optional(inner) | TypeKind::Array(inner) => {
            v.visit_type(inner);
        }
        TypeKind::Dict { key, value } => {
            v.visit_type(key);
            v.visit_type(value);
        }
        TypeKind::Tuple(elems) => {
            for elem in elems {
                v.visit_type(&elem.ty);
            }
        }
        TypeKind::Func {
            params,
            ret,
            bounds,
        } => {
            for p in params {
                v.visit_type(p);
            }
            v.visit_type(ret);
            for b in bounds {
                walk_trait_bound(v, b);
            }
        }
        TypeKind::Existential(bounds) => {
            for b in bounds {
                walk_trait_bound(v, b);
            }
        }
        TypeKind::Error => {}
    }
}
