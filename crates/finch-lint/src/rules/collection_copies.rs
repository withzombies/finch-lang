//! `L0029` (`collection-copied-in-loop`): an update inside a loop that has to
//! copy a whole collection on every iteration.
//!
//! Assigning an updated collection, or a struct holding one, back to where
//! it came from normally reuses the storage. Report only the shapes for
//! which the compiler has to keep the old value complete:
//!
//! - Handwritten hashing or equality of a key can read the field.
//! - A method that does more than return `self.copy(...)` runs while the
//!   field still holds the collection.

use std::collections::{BTreeMap, BTreeSet};

use finch_sema::hir::{HirAssignTarget, HirStmt, HirStmtKind};
use finch_sema::single_copy::{single_copy, struct_copy};
use finch_sema::visit::{self, Visitor};
use finch_sema::{CallTarget, DefId, HirBlock, HirExpr, HirExprKind, HirFunction, Ty, WellKnown};
use finch_syntax::ast::AssignOp;

use crate::rules::LintContext;
use crate::{CheckedModules, LintCode};

pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if !ctx.config.is_enabled(LintCode::L0029) {
        return;
    }
    let program = Program {
        functions: modules
            .values()
            .flat_map(|module| module.callables())
            .map(|function| (function.def_id, function))
            .collect(),
        handwritten: modules
            .values()
            .flat_map(|module| &module.impls)
            .filter(|found| {
                !found.is_synthesized
                    && found.trait_def.is_some_and(|id| {
                        id == WellKnown::Hashable.def_id() || id == WellKnown::Equatable.def_id()
                    })
            })
            .filter_map(|found| found.target_ty.nominal_def())
            .collect(),
        names: modules
            .values()
            .flat_map(|module| {
                let structs = module.structs.iter().map(|s| (s.def_id, s.name.as_str()));
                let enums = module.enums.iter().map(|e| (e.def_id, e.name.as_str()));
                structs.chain(enums)
            })
            .collect(),
    };
    ctx.for_each_body(modules, |_, body, ctx| {
        visit::visit_block(
            body,
            &mut Loops {
                program: &program,
                ctx,
            },
        );
    });
}

struct Program<'a> {
    functions: BTreeMap<DefId, &'a HirFunction>,
    /// Types with their own hashing or equality.
    handwritten: BTreeSet<DefId>,
    names: BTreeMap<DefId, &'a str>,
}

enum Copies<'a> {
    Key(&'a str),
    Method(&'a str),
}

/// A place that names the same storage each time, without its indices.
#[derive(PartialEq)]
struct Path {
    root: finch_sema::LocalId,
    fields: Vec<usize>,
    in_class: bool,
}

fn path(expr: &HirExpr) -> Option<Path> {
    match &expr.kind {
        HirExprKind::Local(root) => Some(Path {
            root: *root,
            fields: Vec::new(),
            in_class: false,
        }),
        HirExprKind::FieldAccess {
            receiver,
            field_index,
            is_class_field,
            ..
        } => field(receiver, *field_index, *is_class_field),
        _ => None,
    }
}

fn field(receiver: &HirExpr, index: usize, in_class: bool) -> Option<Path> {
    let mut path = path(receiver)?;
    path.fields.push(index);
    path.in_class |= in_class;
    Some(path)
}

/// The receiver and method of a call that returns an updated collection.
fn collection_update(expr: &HirExpr) -> Option<&HirExpr> {
    let HirExprKind::Call {
        receiver: Some(receiver),
        target: CallTarget::Direct { def_id, .. },
        ..
    } = &expr.kind
    else {
        return None;
    };
    matches!(
        WellKnown::from_def_id(*def_id)?,
        WellKnown::ArrayAppendingMethod
            | WellKnown::ArrayAppendingContentsOfMethod
            | WellKnown::ArrayReplacingAtWithMethod
            | WellKnown::ArrayInsertingAtMethod
            | WellKnown::ArrayRemovingAtMethod
            | WellKnown::ArrayRemovingFirstMethod
            | WellKnown::ArrayRemovingLastMethod
            | WellKnown::DictInsertingForKeyMethod
            | WellKnown::DictRemovingMethod
            | WellKnown::SetInsertingMethod
            | WellKnown::SetRemovingMethod
    )
    .then_some(&**receiver)
}

impl<'a> Program<'a> {
    fn handwritten_key(&self, collection: &Ty) -> Option<Copies<'a>> {
        let (Ty::Dict(key, _) | Ty::Set(key)) = collection else {
            return None;
        };
        let def = key
            .nominal_def()
            .filter(|def| self.handwritten.contains(def))?;
        self.names.get(&def).copied().map(Copies::Key)
    }

    /// Why evaluating `value` for `target` cannot reuse its collection.
    fn copies(&self, target: &Path, value: &HirExpr) -> Option<Copies<'a>> {
        if let Some(receiver) = collection_update(value) {
            // The last use of a plain local moves its collection.
            return (target.in_class && path(receiver)? == *target)
                .then(|| self.handwritten_key(&receiver.ty))?;
        }
        if let Some(copy) = struct_copy(value) {
            return (path(copy.receiver)? == *target).then(|| self.replaced_key(copy.args))?;
        }
        let HirExprKind::Call {
            receiver: Some(receiver),
            target: CallTarget::Direct { def_id, .. },
            ..
        } = &value.kind
        else {
            return None;
        };
        if path(receiver)? != *target
            || !matches!(receiver.ty, Ty::Struct { .. })
            || receiver.ty != value.ty
        {
            return None;
        }
        let function: &'a HirFunction = self.functions.get(def_id)?;
        if let Some((_, copy)) = single_copy(function) {
            return self.replaced_key(copy.args);
        }
        (target.in_class && updates_own_collection(function))
            .then_some(Copies::Method(function.name.as_str()))
    }

    fn replaced_key(&self, args: &[HirExpr]) -> Option<Copies<'a>> {
        args.iter()
            .filter_map(collection_update)
            .find_map(|receiver| self.handwritten_key(&receiver.ty))
    }
}

/// Whether the body updates a collection stored in a field of `self`.
fn updates_own_collection(function: &HirFunction) -> bool {
    let Some(own) = function.locals.iter().find(|local| local.is_self) else {
        return false;
    };
    let Some(body) = &function.body else {
        return false;
    };
    let mut found = false;
    visit::visit_block(body, &mut |expr: &HirExpr| {
        found |= collection_update(expr)
            .and_then(path)
            .is_some_and(|path| path.root == own.id && !path.fields.is_empty());
        true
    });
    found
}

struct Loops<'a, 'b, 'c> {
    program: &'a Program<'b>,
    ctx: &'a mut LintContext<'c>,
}

impl Visitor for Loops<'_, '_, '_> {
    fn loop_body(&mut self, body: &HirBlock) -> bool {
        visit::visit_block(
            body,
            &mut Updates {
                program: self.program,
                ctx: self.ctx,
            },
        );
        false // The inner walk already visited all nested loops.
    }
}

struct Updates<'a, 'b, 'c> {
    program: &'a Program<'b>,
    ctx: &'a mut LintContext<'c>,
}

impl Visitor for Updates<'_, '_, '_> {
    fn statement(&mut self, statement: &HirStmt) {
        let HirStmtKind::Assign {
            target,
            op: AssignOp::Assign,
            value,
        } = &statement.kind
        else {
            return;
        };
        let copies = match target {
            HirAssignTarget::Local(root) => self.program.copies(
                &Path {
                    root: *root,
                    fields: Vec::new(),
                    in_class: false,
                },
                value,
            ),
            HirAssignTarget::Field {
                receiver,
                field_index,
                is_class_field,
                is_weak: false,
                ..
            } => field(receiver, *field_index, *is_class_field)
                .and_then(|target| self.program.copies(&target, value)),
            // `self.map[key] = value` is an insertion.
            HirAssignTarget::Index {
                receiver,
                is_dict: true,
                ..
            } => path(receiver)
                .filter(|target| target.in_class)
                .and_then(|_| self.program.handwritten_key(&receiver.ty)),
            _ => None,
        };
        let (message, help) = match copies {
            None => return,
            Some(Copies::Key(key)) => (
                format!(
                    "this copies the whole collection on every iteration, because `{key}` has its own hashing or equality"
                ),
                format!(
                    "request `Equatable, Hashable` in the header of `{key}` if the generated ones will do, or build the collection in a local variable and store it after the loop"
                ),
            ),
            Some(Copies::Method(name)) => (
                format!(
                    "`{name}` copies the whole collection on every iteration, because the field keeps the old value while it runs"
                ),
                format!(
                    "make `self.copy(...)` the whole body of `{name}`, or update a local variable and store it after the loop"
                ),
            ),
        };
        self.ctx.emit_warning(
            LintCode::L0029,
            statement.span,
            message,
            "the time grows with the size of the collection",
            help,
        );
    }
}
