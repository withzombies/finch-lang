//! `L0029` (`collection-copied-in-loop`): an update inside a loop that has to
//! copy a whole collection on every iteration.
//!
//! The compiler reuses the storage when a collection, or a value holding one,
//! is assigned back to where it came from. [`finch_sema::updates`] decides
//! when it has to keep the old value complete instead:
//!
//! - Handwritten hashing or equality of a key can read the variable.
//! - Merging a dictionary can release any number of class instances, and a
//!   `drop` can read the variable.
//!
//! A field of an object can also keep its value during a call. See
//! [`super::field_copies`].

use std::collections::{BTreeMap, BTreeSet};

use finch_sema::hir::{
    HirAssignTarget, HirBlock, HirClass, HirConformance, HirEnum, HirPatternKind, HirStmt,
    HirStmtKind, HirStruct,
};
use finch_sema::updates::{
    Declarations, KeepsOld, Shape, Source, UpdateKind, call_inputs, expansion, input_names,
    keeps_old, place, rebuild, update,
};
use finch_sema::visit::{self, Visitor};
use finch_sema::{
    CallTarget, CallableKey, DefId, HirExpr, HirExprKind, HirFunction, LocalId, Ty, WellKnown,
};
use finch_syntax::ast::AssignOp;

use crate::rules::LintContext;
use crate::{CheckedModules, LintCode};

/// The declarations of all modules by identity.
pub(crate) struct Program<'a> {
    functions: BTreeMap<DefId, &'a HirFunction>,
    structs: BTreeMap<DefId, &'a HirStruct>,
    enums: BTreeMap<DefId, &'a HirEnum>,
    classes: BTreeMap<DefId, &'a HirClass>,
    /// Each trait with a type that implements it by hand.
    handwritten: BTreeSet<(DefId, DefId)>,
    /// Methods by trait, implementing type and requirement.
    methods: BTreeMap<(DefId, DefId, &'a CallableKey), &'a HirFunction>,
}

impl Declarations for Program<'_> {
    fn structure(&self, def: DefId) -> Option<&HirStruct> {
        self.structs.get(&def).copied()
    }

    fn enumeration(&self, def: DefId) -> Option<&HirEnum> {
        self.enums.get(&def).copied()
    }

    fn class(&self, def: DefId) -> Option<&HirClass> {
        self.classes.get(&def).copied()
    }

    fn is_generated(&self, ty: &Ty, conformance: WellKnown) -> bool {
        ty.nominal_def()
            .is_some_and(|def| !self.handwritten.contains(&(conformance.def_id(), def)))
    }
}

/// What makes an update copy the collection.
enum Copies<'a> {
    Key(&'a str),
    Values,
}

/// What keeps the old value while the next one is evaluated.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// The last use of a plain local moves its value.
    Nobody,
    /// A part of a local, which gives it up to a call that returns the next one.
    Variable,
    /// A field that others can reach.
    Object,
}

impl Holder {
    fn of(place: &Source) -> Self {
        match (place.in_class, place.path.is_empty()) {
            (true, _) => Self::Object,
            (false, false) => Self::Variable,
            (false, true) => Self::Nobody,
        }
    }
}

impl<'a> Program<'a> {
    pub(crate) fn new(modules: &'a CheckedModules, conformances: &[HirConformance]) -> Self {
        let all = || modules.values();
        let impls = || {
            all().flat_map(|module| &module.impls).filter_map(|found| {
                let target = found.target_ty.nominal_def()?;
                Some((found.trait_def?, target, found))
            })
        };
        Self {
            functions: all()
                .flat_map(|module| module.callables())
                .map(|function| (function.def_id, function))
                .collect(),
            structs: all()
                .flat_map(|module| &module.structs)
                .map(|found| (found.def_id, found))
                .collect(),
            enums: all()
                .flat_map(|module| &module.enums)
                .map(|found| (found.def_id, found))
                .collect(),
            classes: all()
                .flat_map(|module| &module.classes)
                .map(|found| (found.def_id, found))
                .collect(),
            handwritten: impls()
                .filter(|(_, _, found)| !found.is_synthesized)
                .map(|(conformance, target, _)| (conformance, target))
                // An external `.meta` supplies conformances without impl bodies.
                .chain(
                    conformances
                        .iter()
                        .filter(|found| !found.is_synthesized)
                        .filter_map(|found| {
                            Some((found.trait_def, found.target_ty.nominal_def()?))
                        }),
                )
                .collect(),
            methods: impls()
                .flat_map(|(conformance, target, found)| {
                    let methods = found.methods.iter();
                    methods.map(move |method| ((conformance, target, &method.callable_key), method))
                })
                .collect(),
        }
    }

    fn name(&self, ty: &Ty) -> Option<&'a str> {
        let def = ty.nominal_def()?;
        let structs = self.structs.get(&def).map(|found| &found.name);
        let enums = || self.enums.get(&def).map(|found| &found.name);
        let classes = || self.classes.get(&def).map(|found| &found.name);
        structs.or_else(enums).or_else(classes).map(String::as_str)
    }

    /// Why an update of `collection` cannot empty the place that holds it. A
    /// generic function has no answer for its own type parameters.
    fn keeps_old(&self, kind: UpdateKind, collection: &Ty) -> Option<Copies<'a>> {
        if collection.mentions_param() {
            return None;
        }
        match keeps_old(kind, collection, self)? {
            KeepsOld::Key(ty) => self.name(&ty).map(Copies::Key),
            KeepsOld::Values => Some(Copies::Values),
        }
    }

    /// Why evaluating `value` copies the collection it takes from `target`.
    /// `holder` tells what still holds it at the same time, and
    /// `depth` counts the calls whose bodies the caller evaluates.
    fn copies(
        &self,
        target: &Source,
        holder: Holder,
        value: &HirExpr,
        depth: usize,
    ) -> Option<Copies<'a>> {
        if let Some(update) = update(value) {
            if holder == Holder::Nobody || place(update.receiver).as_ref() != Some(target) {
                return None;
            }
            return self.keeps_old(update.kind, &update.receiver.ty);
        }
        if let Some(whole) = rebuild(value) {
            // Without knowing the active case there is no path to a payload.
            if matches!(whole.shape, Shape::Case(_)) {
                return None;
            }
            return whole.parts.iter().find_map(|(index, part)| {
                let holder = match holder {
                    Holder::Object => Holder::Object,
                    _ => Holder::Variable,
                };
                self.copies(&target.clone().part(*index, false), holder, part, depth)
            });
        }
        let function = self.called(value)?;
        // The parameter that receives the old value.
        let (param, _) = input_names(function)
            .zip(call_inputs(value))
            .find(|(_, input)| input.ty == value.ty && place(input).as_ref() == Some(target))?;
        let body = self.expanded(value, depth)?;
        self.copies(&Source::local(param), holder, body, depth + 1)
    }

    /// The function that a call always reaches.
    pub(super) fn called(&self, call: &HirExpr) -> Option<&'a HirFunction> {
        let HirExprKind::Call {
            receiver, target, ..
        } = &call.kind
        else {
            return None;
        };
        match target {
            CallTarget::Direct { def_id, .. } => self.functions.get(def_id).copied(),
            CallTarget::TraitConformance {
                trait_def,
                method_def,
                static_receiver,
                ..
            } => {
                let owner = receiver.as_deref().map(|value| &value.ty);
                let owner = owner.or(static_receiver.as_deref())?.nominal_def()?;
                let requirement = self.functions.get(method_def).copied()?;
                let key = (*trait_def, owner, &requirement.callable_key);
                self.methods.get(&key).copied().or(Some(requirement))
            }
            _ => None,
        }
    }

    /// The input of a call whose collections the function changes, if it gives
    /// back a value of the same type.
    pub(crate) fn updated_input<'e>(&self, call: &'e HirExpr) -> Option<&'e HirExpr> {
        let function = self.called(call)?;
        let mut inputs = input_names(function).zip(call_inputs(call));
        let found = inputs.find(|(param, input)| {
            input.ty == call.ty && self.updates_part(function, *param, &mut BTreeSet::new())
        });
        found.map(|(_, input)| input)
    }

    pub(super) fn function(&self, def: DefId) -> Option<&'a HirFunction> {
        self.functions.get(&def).copied()
    }

    pub(super) fn function_name(&self, def: DefId) -> &'a str {
        self.function(def).map_or("", |found| &found.name)
    }

    pub(super) fn is_actor(&self, ty: &Ty) -> bool {
        let class = ty.nominal_def().and_then(|def| self.classes.get(&def));
        class.is_some_and(|class| class.is_actor)
    }

    /// The method with which a type implements a trait of the language.
    pub(super) fn witness(
        &self,
        conformance: WellKnown,
        name: &str,
        ty: &Ty,
    ) -> Option<&'a HirFunction> {
        let owner = (conformance.def_id(), ty.nominal_def()?);
        let mut methods = self.methods.iter();
        let found = methods.find(|((conformance, target, key), _)| {
            (*conformance, *target) == owner && key.base_name == name
        });
        found.map(|(_, method)| *method)
    }

    /// The `drop` methods of the objects that a value of this type can own.
    pub(super) fn drops(&self, ty: &Ty) -> Vec<&'a HirFunction> {
        let mut seen = BTreeSet::new();
        let mut pending = vec![ty];
        let mut found = Vec::new();
        while let Some(ty) = pending.pop() {
            match ty {
                Ty::Array(item) | Ty::Set(item) | Ty::Optional(item) => pending.push(item),
                Ty::Dict(left, right)
                | Ty::Result {
                    ok: left,
                    err: right,
                } => pending.extend([&**left, &**right]),
                Ty::Tuple(items) => pending.extend(items.iter().map(|item| &item.ty)),
                Ty::Struct { args, .. } | Ty::Class { args, .. } | Ty::Enum { args, .. } => {
                    pending.extend(args);
                }
                _ => {}
            }
            let Some(def) = ty.nominal_def().filter(|def| seen.insert(*def)) else {
                continue;
            };
            found.extend(self.witness(WellKnown::Drop, "drop", ty));
            let structs = self.structs.get(&def).map(|found| &found.fields);
            let classes = self.classes.get(&def).map(|found| &found.fields);
            let fields = structs.or(classes).into_iter().flatten();
            pending.extend(fields.filter(|field| !field.is_weak).map(|field| &field.ty));
            let cases = self
                .enums
                .get(&def)
                .into_iter()
                .flat_map(|found| &found.cases);
            pending.extend(cases.flat_map(|case| &case.payload));
        }
        found
    }

    /// The body of a call that the caller evaluates itself.
    pub(super) fn expanded(&self, call: &HirExpr, depth: usize) -> Option<&'a HirExpr> {
        let function = self.called(call)?;
        let passes_unchanged = |wanted: &Ty, arg: &HirExpr| {
            !wanted.is_noncopyable() && (wanted.mentions_param() || *wanted == arg.ty)
        };
        expansion(call, function, depth, self, passes_unchanged).map(|found| found.body)
    }

    /// Like [`Self::updates_part`], and also through variables: `var all =
    /// self.all`, and then `all[key] = value`.
    pub(super) fn changes_part(&self, function: &HirFunction, param: LocalId) -> bool {
        self.updates_part(function, param, &mut BTreeSet::new())
            || function
                .body
                .as_ref()
                .is_some_and(|body| changes_variable(body, param))
    }

    pub(crate) fn field_count(&self, ty: &Ty) -> Option<usize> {
        Some(self.structs.get(&ty.nominal_def()?)?.fields.len())
    }

    /// Whether the body updates a collection that `param` is or contains, or
    /// passes `param` on to a function that does. Text is usually short, and
    /// a class instance keeps its own collections.
    fn updates_part(
        &self,
        function: &HirFunction,
        param: LocalId,
        seen: &mut BTreeSet<DefId>,
    ) -> bool {
        let Some(body) = &function.body else {
            return false;
        };
        if !seen.insert(function.def_id) {
            return false;
        }
        let is_part = |expr: &HirExpr| {
            place(expr).is_some_and(|found| found.local == param && !found.in_class)
        };
        let mut found = false;
        visit::visit_block(body, &mut |expr: &HirExpr| {
            found |= match update(expr) {
                Some(update) => update.kind != UpdateKind::StringJoin && is_part(update.receiver),
                None => self.called(expr).is_some_and(|callee| {
                    input_names(callee)
                        .zip(call_inputs(expr))
                        .filter(|(_, input)| input.ty == expr.ty && is_part(input))
                        .any(|(inner, _)| self.updates_part(callee, inner, seen))
                }),
            };
            true
        });
        found
    }
}

/// Whether a variable that begins as a part of `param` is changed later.
fn changes_variable(body: &HirBlock, param: LocalId) -> bool {
    struct Variables {
        parts: BTreeSet<LocalId>,
        is_changed: bool,
    }
    impl Variables {
        fn holds(&self, expr: &HirExpr) -> bool {
            place(expr).is_some_and(|found| !found.in_class && self.parts.contains(&found.local))
        }
    }
    impl Visitor<'_> for Variables {
        fn statement(&mut self, statement: &HirStmt) {
            match &statement.kind {
                HirStmtKind::Let {
                    pattern,
                    init: Some(init),
                }
                | HirStmtKind::Var {
                    pattern,
                    init: Some(init),
                } if self.holds(init) => {
                    if let HirPatternKind::Binding(local) = pattern.kind {
                        self.parts.insert(local);
                    }
                }
                HirStmtKind::Assign {
                    target: HirAssignTarget::Index { receiver, .. },
                    ..
                } => self.is_changed |= self.holds(receiver),
                _ => {}
            }
        }
        fn expression(&mut self, expr: &HirExpr) -> bool {
            let update = update(expr).filter(|found| found.kind != UpdateKind::StringJoin);
            self.is_changed |= update.is_some_and(|found| self.holds(found.receiver));
            true
        }
    }
    let mut variables = Variables {
        parts: [param].into(),
        is_changed: false,
    };
    visit::visit_block(body, &mut variables);
    variables.is_changed
}

pub(crate) fn check_loop_statement(
    program: &Program<'_>,
    statement: &HirStmt,
    ctx: &mut LintContext<'_>,
) {
    let HirStmtKind::Assign {
        target,
        op: AssignOp::Assign,
        value,
    } = &statement.kind
    else {
        return;
    };
    let stored = match target {
        HirAssignTarget::Local(root) => Some(Source::local(*root)),
        HirAssignTarget::Field {
            receiver,
            field_index,
            is_class_field,
            is_weak: false,
            ..
        } => place(receiver).map(|found| found.part(*field_index, *is_class_field)),
        HirAssignTarget::Index {
            receiver,
            is_dict: true,
            ..
        } => place(receiver),
        _ => None,
    };
    let Some(stored) = stored else { return };
    let copies = match target {
        // `self.map[key] = value` is an insertion.
        HirAssignTarget::Index { receiver, .. } => (Holder::of(&stored) != Holder::Nobody)
            .then(|| program.keeps_old(UpdateKind::DictInsert, &receiver.ty))
            .flatten(),
        _ => program.copies(&stored, Holder::of(&stored), value, 0),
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
    };
    ctx.emit_warning(
        LintCode::L0029,
        statement.span,
        message,
        "the time grows with the size of the collection",
        help,
    );
}
