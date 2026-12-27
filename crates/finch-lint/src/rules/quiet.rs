//! What a call does that keeps a field from giving up its value.
//!
//! `finch-mir` answers the same question for the finished program, in
//! `passes/quiet.rs`. Here it is asked of the source, so that a warning can
//! name the call and its place. Nothing is said about a method of a type
//! parameter, since the answer can differ between the types of one program.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;

use finch_diagnostics::Span;
use finch_sema::hir::{HirAssignTarget, HirClosureCapture, HirPatternKind, HirStmt, HirStmtKind};
use finch_sema::updates::{call_inputs, input_names};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, DefId, ExitEffectSummary, HirBlock, HirExpr, HirExprKind, HirFunction, LocalId, Ty,
    WellKnown,
};
use finch_syntax::ast::{BinaryOp, UnaryOp};

use super::collection_copies::Program;

/// A field of every object of a class.
pub(super) type Field = (DefId, usize);

/// Why a call is not quiet.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Reason {
    Waits,
    Closure,
    TraitObject,
    Foreign,
    Cleanup,
    Leaves,
    Reads,
}

#[derive(Clone)]
pub(super) struct Found {
    pub reason: Reason,
    /// The function that is called there, or the field. Empty for one that
    /// the compiler brings along.
    pub name: String,
    pub at: Span,
}

impl Found {
    /// What happens at the place.
    pub(super) fn label(&self) -> String {
        let name = match self.name.as_str() {
            "" => "this".to_owned(),
            name => format!("`{name}`"),
        };
        match self.reason {
            Reason::Waits => format!("{name} can wait or start a task"),
            Reason::Closure => "nothing tells what this closure does".to_owned(),
            Reason::TraitObject => format!("any type can stand behind {name}"),
            Reason::Foreign => format!("{name} is no Finch code"),
            Reason::Cleanup => format!("{name} runs an exit action"),
            Reason::Leaves => "this can leave before the new value is stored".to_owned(),
            Reason::Reads => format!("this looks at {name}"),
        }
    }
}

/// The closures that the names of a function stand for. No entry means that
/// the caller chooses.
pub(super) type Closures<'a> = Rc<BTreeMap<LocalId, Closure<'a>>>;

#[derive(Clone)]
pub(super) struct Closure<'a> {
    body: &'a HirBlock,
    around: Closures<'a>,
}

/// Functions that call each other with closures end here.
const MAX_DEPTH: usize = 24;

pub(super) struct Search<'p, 'a> {
    pub program: &'p Program<'a>,
    pub effects: &'p HashMap<DefId, ExitEffectSummary>,
    /// Whether warnings can point to a place. Otherwise they name the call
    /// that leads there.
    pub is_shown: &'p dyn Fn(Span) -> bool,
    /// The field without a value. A value under a lock has none.
    pub field: Option<Field>,
    /// Functions without closures that do nothing of interest.
    seen: BTreeSet<DefId>,
    depth: usize,
}

impl<'p, 'a> Search<'p, 'a> {
    pub(super) fn new(
        program: &'p Program<'a>,
        effects: &'p HashMap<DefId, ExitEffectSummary>,
        is_shown: &'p dyn Fn(Span) -> bool,
        field: Option<Field>,
    ) -> Self {
        Self {
            program,
            effects,
            is_shown,
            field,
            seen: BTreeSet::new(),
            depth: 0,
        }
    }

    /// The closures that `body` gives a name with `let`.
    pub(super) fn closures(body: &'a HirBlock) -> Closures<'a> {
        named(body, &Closures::default())
    }

    /// The first thing that evaluating `expr` does, with its operands.
    pub(super) fn expression(
        &mut self,
        expr: &'a HirExpr,
        closures: &Closures<'a>,
    ) -> Option<Found> {
        let mut walk = Walk {
            search: self,
            closures: Rc::clone(closures),
            found: None,
        };
        visit::visit_expr(expr, &mut walk);
        walk.found
    }

    fn block(&mut self, block: &'a HirBlock, closures: Closures<'a>) -> Option<Found> {
        let mut walk = Walk {
            search: self,
            closures,
            found: None,
        };
        visit::visit_block(block, &mut walk);
        walk.found
    }

    /// What a call or an operator does itself, after its operands.
    pub(super) fn call(&mut self, expr: &'a HirExpr, closures: &Closures<'a>) -> Option<Found> {
        let (name, found) = self.callee(expr, closures)?;
        if (self.is_shown)(found.at) {
            return Some(found);
        }
        // Everything behind this call is in a library.
        let name = if found.reason == Reason::Reads {
            found.name
        } else {
            name
        };
        let at = expr.span;
        Some(Found { name, at, ..found })
    }

    /// The name of what is called, and what it does.
    fn callee(&mut self, expr: &'a HirExpr, closures: &Closures<'a>) -> Option<(String, Found)> {
        let here = |reason, name: &str| {
            let found = Found {
                reason,
                name: name.to_owned(),
                at: expr.span,
            };
            Some((name.to_owned(), found))
        };
        let HirExprKind::Call {
            callee,
            receiver,
            target,
            args,
        } = &expr.kind
        else {
            let function = behind_operator(self.program, expr)?;
            let found = self.function(function, Closures::default())?;
            return Some((function.name.clone(), found));
        };
        match target {
            CallTarget::Direct { def_id, .. }
            | CallTarget::TraitConformance {
                method_def: def_id, ..
            } => {
                if [WellKnown::Scoped, WellKnown::ScopedAcquire]
                    .iter()
                    .any(|scoped| scoped.def_id() == *def_id)
                {
                    return here(Reason::Cleanup, "scoped");
                }
                let function = self.program.called(expr);
                let name = function.map_or_else(String::new, |f| f.name.clone());
                // It writes the line without giving up its turn, and no
                // cancellation can stop it there.
                if *def_id == WellKnown::Print.def_id() {
                    return None;
                }
                if receiver.as_ref().is_some_and(|r| self.is_actor(&r.ty))
                    || self.effects.get(def_id).is_some_and(|known| {
                        function.is_none_or(|f| f.body.is_none())
                            && (known.can_park || known.can_block || known.can_spawn)
                    })
                {
                    return here(Reason::Waits, &name);
                }
                let Some(function) = function.filter(|f| f.body.is_some()) else {
                    // The runtime calls each closure that it gets.
                    let mut given = args.iter().filter(|arg| matches!(arg.ty, Ty::Fn { .. }));
                    return given.find_map(|arg| {
                        let found = self.given(arg, closures)?;
                        Some((found.name.clone(), found))
                    });
                };
                let mut inside = BTreeMap::new();
                for (param, input) in input_names(function).zip(call_inputs(expr)) {
                    if let Some(closure) = closure_of(input, closures) {
                        inside.insert(param, closure);
                    }
                }
                let found = self.function(function, Rc::new(inside))?;
                if found.reason == Reason::Closure {
                    // Name the argument here instead of the parameter there.
                    let unknown = args.iter().find(|arg| {
                        matches!(arg.ty, Ty::Fn { .. }) && closure_of(arg, closures).is_none()
                    });
                    if let Some(arg) = unknown {
                        let found = Self::unknown(arg);
                        return Some((name, found));
                    }
                }
                Some((name, found))
            }
            CallTarget::Indirect => {
                let called = callee.as_deref()?;
                let found = self.given(called, closures)?;
                Some((found.name.clone(), found))
            }
            CallTarget::ExistentialWitness { method_def, .. } => {
                here(Reason::TraitObject, self.program.function_name(*method_def))
            }
            CallTarget::ExternalFfi { c_symbol, .. } => here(Reason::Foreign, c_symbol),
            _ => None,
        }
    }

    fn unknown(closure: &HirExpr) -> Found {
        Found {
            reason: Reason::Closure,
            name: String::new(),
            at: closure.span,
        }
    }

    /// What a closure does that is called.
    fn given(&mut self, closure: &'a HirExpr, closures: &Closures<'a>) -> Option<Found> {
        if let HirExprKind::FuncRef { def_id, .. } = &closure.kind {
            let function = self.program.function(*def_id)?;
            return self.function(function, Closures::default());
        }
        let Some(known) = closure_of(closure, closures) else {
            return Some(Self::unknown(closure));
        };
        self.deeper(|this| this.block(known.body, known.around))
    }

    pub(super) fn function(
        &mut self,
        function: &'a HirFunction,
        closures: Closures<'a>,
    ) -> Option<Found> {
        let body = function.body.as_ref()?;
        let takes_closures = function
            .params
            .iter()
            .any(|p| matches!(p.ty, Ty::Fn { .. }));
        if !takes_closures && !self.seen.insert(function.def_id) {
            return None;
        }
        let closures = named(body, &closures);
        self.deeper(|this| this.block(body, closures))
    }

    fn deeper(&mut self, search: impl FnOnce(&mut Self) -> Option<Found>) -> Option<Found> {
        if self.depth == MAX_DEPTH {
            return None;
        }
        self.depth += 1;
        let found = search(self);
        self.depth -= 1;
        found
    }

    /// The `drop` methods that end a value of this type.
    pub(super) fn drops(&mut self, ty: &Ty) -> Option<Found> {
        let field = self.field?;
        let methods = self.program.drops(ty);
        methods.into_iter().find_map(|method| {
            let mut own = Search::new(self.program, self.effects, self.is_shown, Some(field));
            own.function(method, Closures::default())
                .filter(|found| found.reason == Reason::Reads)
        })
    }

    fn is_actor(&self, ty: &Ty) -> bool {
        self.program.is_actor(ty)
    }
}

/// The method that an operator of the program's own types stands for.
pub(super) fn behind_operator<'a>(
    program: &Program<'a>,
    expr: &HirExpr,
) -> Option<&'a HirFunction> {
    match &expr.kind {
        HirExprKind::Binary { op, lhs, .. } => behind_binary(program, *op, &lhs.ty),
        HirExprKind::Unary {
            op: UnaryOp::Neg,
            operand,
        } => program.witness(WellKnown::Signed, "negated", &operand.ty),
        _ => None,
    }
}

pub(super) fn behind_binary<'a>(
    program: &Program<'a>,
    op: BinaryOp,
    ty: &Ty,
) -> Option<&'a HirFunction> {
    let (conformance, name) = match op {
        BinaryOp::Eq | BinaryOp::Ne => (WellKnown::Equatable, "equals"),
        BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge => {
            (WellKnown::Comparable, "compare")
        }
        BinaryOp::Add => (WellKnown::Addable, "adding"),
        BinaryOp::Sub => (WellKnown::Additive, "subtracting"),
        BinaryOp::Mul => (WellKnown::Multiplicative, "multiplied"),
        BinaryOp::Div => (WellKnown::Divisible, "divided"),
        BinaryOp::Rem => (WellKnown::Remainder, "remainder"),
        _ => return None,
    };
    program.witness(conformance, name, ty)
}

/// A closure that is written here or has a name that stands for one.
fn closure_of<'a>(expr: &'a HirExpr, closures: &Closures<'a>) -> Option<Closure<'a>> {
    match &expr.kind {
        HirExprKind::Closure { body, captures, .. } => {
            let keep = |capture: &HirClosureCapture| {
                Some((capture.local, closures.get(&capture.local)?.clone()))
            };
            let around = Rc::new(captures.iter().filter_map(keep).collect());
            Some(Closure {
                body,
                around: named(body, &around),
            })
        }
        HirExprKind::Local(local) => closures.get(local).cloned(),
        HirExprKind::ConvertFunction(inner) => closure_of(inner, closures),
        _ => None,
    }
}

fn named<'a>(body: &'a HirBlock, around: &Closures<'a>) -> Closures<'a> {
    struct Names<'a>(Vec<(LocalId, &'a HirExpr)>);
    impl<'a> Visitor<'a> for Names<'a> {
        fn statement(&mut self, statement: &'a HirStmt) {
            if let HirStmtKind::Let {
                pattern,
                init: Some(init),
            } = &statement.kind
                && let HirPatternKind::Binding(local) = pattern.kind
                && matches!(init.ty, Ty::Fn { .. })
            {
                self.0.push((local, init));
            }
        }
        fn expression(&mut self, expr: &'a HirExpr) -> bool {
            !matches!(expr.kind, HirExprKind::Closure { .. })
        }
    }
    let mut names = Names(Vec::new());
    visit::visit_block(body, &mut names);
    let mut all = Rc::clone(around);
    for (local, init) in names.0 {
        if let Some(closure) = closure_of(init, &all) {
            Rc::make_mut(&mut all).insert(local, closure);
        }
    }
    all
}

/// Looks for the first thing in the way, in the order of the source.
struct Walk<'s, 'p, 'a> {
    search: &'s mut Search<'p, 'a>,
    closures: Closures<'a>,
    found: Option<Found>,
}

impl Walk<'_, '_, '_> {
    fn look(&mut self, found: impl FnOnce(&mut Self) -> Option<Found>) {
        if self.found.is_none() {
            self.found = found(self);
        }
    }

    fn reads(&mut self, object: &HirExpr, index: usize, name: &str, at: Span) {
        if self.search.field == object.ty.nominal_def().map(|class| (class, index)) {
            self.look(|_| {
                Some(Found {
                    reason: Reason::Reads,
                    name: name.to_owned(),
                    at,
                })
            });
        }
    }
}

impl<'a> Visitor<'a> for Walk<'_, '_, 'a> {
    fn statement(&mut self, statement: &'a HirStmt) {
        match &statement.kind {
            HirStmtKind::ParLet { .. } => self.look(|_| {
                Some(Found {
                    reason: Reason::Waits,
                    name: "par let".to_owned(),
                    at: statement.span,
                })
            }),
            HirStmtKind::Assign {
                target:
                    HirAssignTarget::Field {
                        receiver,
                        field_index,
                        field_name,
                        is_class_field: true,
                        ..
                    },
                ..
            } => self.reads(receiver, *field_index, field_name, statement.span),
            _ => {}
        }
    }

    fn expression(&mut self, expr: &'a HirExpr) -> bool {
        if self.found.is_some() {
            return false;
        }
        match &expr.kind {
            // It runs where it is called.
            HirExprKind::Closure { .. } => return false,
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                field_name,
                is_class_field: true,
                ..
            } => self.reads(receiver, *field_index, field_name, expr.span),
            HirExprKind::ComputedPropAccess {
                receiver, prop_def, ..
            } => {
                let actor = self.search.is_actor(&receiver.ty);
                let function = self.search.program.function(*prop_def);
                if let Some(function) = function {
                    self.look(|this| {
                        if actor {
                            return Some(Found {
                                reason: Reason::Waits,
                                name: function.name.clone(),
                                at: expr.span,
                            });
                        }
                        this.search.function(function, Closures::default())
                    });
                }
            }
            HirExprKind::Call { .. } | HirExprKind::Binary { .. } | HirExprKind::Unary { .. } => {
                self.look(|this| {
                    let closures = Rc::clone(&this.closures);
                    this.search.call(expr, &closures)
                });
            }
            _ => {}
        }
        self.found.is_none()
    }
}
