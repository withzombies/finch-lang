//! `L0029` (`collection-copied-in-loop`): an update inside a loop that has to
//! copy a whole collection on every iteration.
//!
//! The compiler reuses the storage when a collection, or a value holding one,
//! is assigned back to where it came from. Report only the shapes for which
//! it has to keep the old value complete:
//!
//! - Handwritten hashing or equality of a key can read the variable.
//! - Merging a dictionary can release any number of class instances, and a
//!   `drop` can read the variable.
//! - A function with more than one expression runs while the variable still
//!   holds the collection.
//!
//! [`finch_sema::updates`] describes these shapes for the compiler as well.

use std::collections::{BTreeMap, BTreeSet};

use finch_sema::hir::{HirAssignTarget, HirStmt, HirStmtKind};
use finch_sema::updates::{Shape, UpdateKind, rebuild, single_expression, update};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, HirBlock, HirExpr, HirExprKind, HirFunction, LocalId, Ty, WellKnown,
};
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
    Values,
    Function(&'a str),
}

/// A place that names the same storage each time.
#[derive(Clone, PartialEq)]
struct Path {
    root: LocalId,
    fields: Vec<usize>,
    in_class: bool,
}

impl Path {
    fn local(root: LocalId) -> Self {
        Self {
            root,
            fields: Vec::new(),
            in_class: false,
        }
    }

    fn part(mut self, index: usize, in_class: bool) -> Self {
        self.fields.push(index);
        self.in_class |= in_class;
        self
    }

    /// The last use of a plain local moves its value. Any other place still
    /// holds the value while the next one is evaluated.
    fn holds_value(&self) -> bool {
        !self.fields.is_empty()
    }
}

fn path(expr: &HirExpr) -> Option<Path> {
    match &expr.kind {
        HirExprKind::Local(root) => Some(Path::local(*root)),
        HirExprKind::FieldAccess {
            receiver,
            field_index,
            is_class_field,
            ..
        } => Some(path(receiver)?.part(*field_index, *is_class_field)),
        HirExprKind::TupleIndex { receiver, index } => {
            Some(path(receiver)?.part(*index as usize, false))
        }
        _ => None,
    }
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

    /// Why an update of `collection` cannot empty the place that holds it.
    fn keeps_old(&self, kind: UpdateKind, collection: &Ty) -> Option<Copies<'a>> {
        if !kind.hashes_keys() {
            return None;
        }
        let merges_instances = kind == UpdateKind::DictMerge
            && matches!(collection, Ty::Dict(_, value) if matches!(**value, Ty::Class { .. }));
        self.handwritten_key(collection)
            .or(merges_instances.then_some(Copies::Values))
    }

    /// Why evaluating `value` copies the collection it takes from `target`.
    /// `held` tells whether that place still holds it at the same time.
    fn copies(&self, target: &Path, held: bool, value: &HirExpr) -> Option<Copies<'a>> {
        if let Some(update) = update(value) {
            return (held && path(update.receiver).as_ref() == Some(target))
                .then(|| self.keeps_old(update.kind, &update.receiver.ty))?;
        }
        if let Some(whole) = rebuild(value) {
            // Without knowing the active case there is no path to a payload.
            if matches!(whole.shape, Shape::Case(_)) {
                return None;
            }
            return whole.parts.iter().find_map(|(index, part)| {
                self.copies(&target.clone().part(*index, false), true, part)
            });
        }
        let HirExprKind::Call {
            receiver,
            target: CallTarget::Direct { def_id, .. },
            args,
            ..
        } = &value.kind
        else {
            return None;
        };
        let function: &'a HirFunction = self.functions.get(def_id)?;
        let own = function.locals.iter().filter(|local| local.is_self);
        let params = own
            .map(|local| local.id)
            .chain(function.params.iter().map(|param| param.local_id));
        // The parameter that receives the old value.
        let (param, _) = params
            .zip(receiver.as_deref().into_iter().chain(args))
            .find(|(_, input)| input.ty == value.ty && path(input).as_ref() == Some(target))?;
        if let Some(body) = single_expression(function) {
            return self.copies(&Path::local(param), held, body);
        }
        (held && updates_collection_in(function, param))
            .then_some(Copies::Function(function.name.as_str()))
    }
}

/// Whether the body updates a collection that `param` is or contains. Text
/// is usually short, and a class instance keeps its own collections.
fn updates_collection_in(function: &HirFunction, param: LocalId) -> bool {
    let Some(body) = &function.body else {
        return false;
    };
    let mut found = false;
    visit::visit_block(body, &mut |expr: &HirExpr| {
        found |= update(expr)
            .filter(|update| update.kind != UpdateKind::StringJoin)
            .and_then(|update| path(update.receiver))
            .is_some_and(|path| path.root == param && !path.in_class);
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
        let place = match target {
            HirAssignTarget::Local(root) => Some(Path::local(*root)),
            HirAssignTarget::Field {
                receiver,
                field_index,
                is_class_field,
                is_weak: false,
                ..
            } => path(receiver).map(|path| path.part(*field_index, *is_class_field)),
            HirAssignTarget::Index {
                receiver,
                is_dict: true,
                ..
            } => path(receiver),
            _ => None,
        };
        let Some(place) = place else { return };
        let copies = match target {
            // `self.map[key] = value` is an insertion.
            HirAssignTarget::Index { receiver, .. } => place
                .holds_value()
                .then(|| self.program.keeps_old(UpdateKind::DictInsert, &receiver.ty))
                .flatten(),
            _ => self.program.copies(&place, place.holds_value(), value),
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
            Some(Copies::Values) => (
                "this copies the whole dictionary on every iteration, because merging can release class instances"
                    .to_owned(),
                "assign each entry with a subscript, or build the dictionary in a local variable and store it after the loop"
                    .to_owned(),
            ),
            Some(Copies::Function(name)) => (
                format!(
                    "`{name}` copies the whole collection on every iteration, because the old value is still stored while it runs"
                ),
                format!(
                    "make the updated value the whole body of `{name}`, or update a local variable and store it after the loop"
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
