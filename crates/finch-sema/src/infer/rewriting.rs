//! What a [`RewriteBodies`](crate::rewrite::RewriteBodies) can ask the checker
//! of the function that it changes.

use std::collections::HashMap;

use finch_diagnostics::Span;
use finch_syntax::ast::{BinaryOp, Block, NodeId};

use super::FnChecker;
use super::methods::supports_operator;
use super::properties::BuiltinProperty;
use crate::collect::FuncSig;
use crate::hir::{HirBlock, HirExpr, HirExprKind, HirLocal, HirStmt};
use crate::ids::{ClosureId, DefId, LocalId, ModuleId, PackageId, WellKnown};
use crate::rewrite::{Declared, DeclaredItem, Tools, Written};
use crate::traits::satisfies_trait;
use crate::ty::{BuiltinOwner, Ty};
use crate::visit::mutable::visit_stmt;

impl FnChecker<'_> {
    /// Let the rewriter of this check change a finished body.
    pub(super) fn rewrite(&mut self, sig: &FuncSig, syntax: &Block, body: &mut HirBlock) {
        let Some(rewriter) = self.ctx.rewriter.clone() else {
            return;
        };
        // A generated trait property reader points at its impl for
        // diagnostics. Only a parsed body has source to rewrite.
        if syntax.id == NodeId::DUMMY {
            return;
        }
        if sig.is_test || self.ctx.in_test_file(sig.span) || self.bag.has_errors() {
            return;
        }
        let Some(module) = self.ctx.modules.get(&sig.module_id) else {
            return;
        };
        let written = Written {
            module: &module.name.clone(),
            kind: sig.kind,
            trait_def: sig.trait_def,
            syntax,
            body,
        };
        rewriter.rewrite(written, self);
    }

    /// Give a closure of the program that is there twice a number of its own.
    pub(super) fn separate_closure(&mut self, expr: &mut HirExpr) {
        if let HirExprKind::Closure { id, .. } = &mut expr.kind {
            *id = ClosureId::new(self.next_closure);
            self.next_closure += 1;
        }
    }
}

impl Tools for FnChecker<'_> {
    fn temporary(&mut self, name: &str, ty: Ty, span: Span) -> LocalId {
        self.add_temporary(name, ty, span)
    }

    fn locals(&self) -> &[HirLocal] {
        &self.locals
    }

    fn has_operator(&self, op: BinaryOp, ty: &Ty) -> bool {
        let satisfies =
            |wanted: WellKnown| satisfies_trait(self.ctx, ty, wanted.def_id(), &self.where_env);
        match op {
            BinaryOp::Eq | BinaryOp::Ne => satisfies(WellKnown::Equatable),
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
                satisfies(WellKnown::Comparable)
            }
            _ => supports_operator(op, ty) || FnChecker::has_operator(self, op, ty),
        }
    }

    fn operation(&self, op: BinaryOp, lhs: HirExpr, rhs: HirExpr, span: Span) -> HirExpr {
        let is_test = matches!(
            op,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        );
        let ty = if is_test { Ty::Bool } else { lhs.ty.clone() };
        FnChecker::operation(self, op, lhs, rhs, ty, span)
    }

    fn separate_closures(&mut self, copy: &mut HirStmt) {
        visit_stmt(copy, &mut |expr: &mut HirExpr| {
            self.separate_closure(expr);
            true
        });
    }

    fn declared_name(&self, def: DefId) -> Option<(&str, &str)> {
        let sig = self.ctx.funcs.get(&def)?;
        let module = match sig.module_id {
            ModuleId::PRELUDE => "",
            id => &self.ctx.modules.get(&id)?.name,
        };
        Some((module, &sig.name))
    }

    fn library(&self) -> Vec<Declared> {
        let mut found = Vec::new();
        for (owner, properties) in BuiltinOwner::ALL.map(|owner| (owner, BuiltinProperty::ALL)) {
            found.extend(properties.map(|property| Declared {
                name: format!("{}.{}", owner.type_name(), property.name()),
                item: DeclaredItem::Property(owner, property),
                parameters: Vec::new(),
            }));
        }
        let builtin = self.ctx.builtin_methods.iter();
        let owners: HashMap<DefId, &str> = builtin
            .flat_map(|(owner, methods)| methods.iter().map(|def| (*def, owner.type_name())))
            .collect();
        let functions = self.ctx.funcs.values();
        let functions = functions.filter(|sig| sig.package_id == PackageId::STD && !sig.is_test);
        found.extend(functions.map(|sig| {
            let owner = owners.get(&sig.def_id).map(|name| (*name).to_owned());
            let owner = owner.or_else(|| Some(self.ctx.def_name(sig.owner_def?)));
            let key = sig.callable_key.selector_string();
            Declared {
                name: self.full_name(sig.module_id, owner.as_deref(), &key),
                item: DeclaredItem::Function(sig.def_id),
                parameters: sig.params.iter().map(|p| p.int_name.clone()).collect(),
            }
        }));
        let enums = self.ctx.enums.values();
        for info in enums.filter(|info| info.package_id == PackageId::STD) {
            found.extend((0..).zip(&info.cases).map(|(tag, case)| Declared {
                name: self.full_name(info.module_id, Some(&info.name), &case.name),
                item: DeclaredItem::Case(info.def_id, tag),
                parameters: Vec::new(),
            }));
        }
        found
    }
}

impl FnChecker<'_> {
    /// `module.Owner.name`. The prelude has no name.
    fn full_name(&self, module: ModuleId, owner: Option<&str>, name: &str) -> String {
        let module = self.ctx.modules.get(&module);
        let module = module.filter(|module| module.id != ModuleId::PRELUDE);
        let module = module.map(|module| module.name.as_str());
        let parts = [module, owner, Some(name)].into_iter().flatten();
        parts.collect::<Vec<_>>().join(".")
    }
}
