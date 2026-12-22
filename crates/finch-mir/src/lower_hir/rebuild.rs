//! Rebuild a value from an old one that is about to be replaced.
//!
//! In `order = order.copy(items: order.items.appending(x))` the old order
//! still holds the array when the append needs it, so an ordinary evaluation
//! copies the array every time. Work in two phases instead. First evaluate
//! every receiver and argument, in source order. User code, `?` and
//! cancellation can only happen here, while the old value is intact. Then
//! apply the collection updates and store the result. No user code runs in
//! that phase, so the old value can give up each collection first.
//!
//! The same applies to a chain of updates, to nested structs and to a method
//! whose whole body is one `self.copy(...)`.

use std::collections::HashMap;

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{HirFunction, HirLocal};
use finch_sema::single_copy::{StructCopy, single_copy, struct_copy};
use finch_sema::{
    CallTarget, HirExpr, HirExprKind, LocalId as SemaLocalId, Ty, TypeParamId, WellKnown,
};

use super::fn_lower::{FnLowerer, LocalBinding};
use super::keys::uses_runtime_key_ops;
use crate::ir::{
    AggregateKind, LocalId, MirConst, MirType, Operand, Place, Projection, Rvalue, StructId,
};

/// Methods inlined inside each other's arguments. Finch programs rarely
/// nest structs deeper, and a recursive type must not expand forever.
const MAX_INLINED: usize = 4;

/// A value whose operands are evaluated but whose updates are still pending.
enum Rebuild {
    Ready(LocalId),
    Update {
        method: WellKnown,
        source: Box<Rebuild>,
        args: Vec<LocalId>,
        ty: Ty,
        span: Span,
    },
    /// `source.copy(...)` with only the replaced fields listed.
    Struct {
        id: StructId,
        source: LocalId,
        fields: Vec<(usize, Rebuild)>,
        /// Arguments of an inlined method.
        bound: Vec<LocalId>,
        span: Span,
    },
}

/// Where the value about to be replaced still holds a collection.
#[derive(Clone)]
enum Stale {
    Place(Place),
    /// An array gives up and takes back whole elements. `path` leads to the
    /// collection inside `copy`, which holds the current element.
    Element {
        slot: Place,
        copy: LocalId,
        path: Place,
    },
}

impl Stale {
    fn field(&self, index: usize) -> Self {
        match self.clone() {
            Self::Place(place) => Self::Place(place.field(index)),
            Self::Element { slot, copy, path } => Self::Element {
                slot,
                copy,
                path: path.field(index),
            },
        }
    }
}

/// A call to a method whose body is `self.copy(...)`.
struct Inlined<'pkg> {
    function: &'pkg HirFunction,
    self_id: SemaLocalId,
    owner: Ty,
    subst: HashMap<TypeParamId, Ty>,
    copy: StructCopy<'pkg>,
}

/// The names and types one function body can refer to.
struct Names {
    subst: HashMap<TypeParamId, Ty>,
    self_ty: Option<Ty>,
    self_id: Option<SemaLocalId>,
    locals: HashMap<SemaLocalId, LocalBinding>,
    tys: HashMap<SemaLocalId, Ty>,
    meta: HashMap<SemaLocalId, HirLocal>,
}

impl<'pkg> FnLowerer<'_, 'pkg> {
    /// Evaluate the new value of `place`, letting its old value give up each
    /// collection the update can reuse. The caller stores the result and
    /// then releases `dead`. `None` leaves an ordinary evaluation to do.
    pub(super) fn rebuild_in_place(
        &mut self,
        place: &Place,
        value: &HirExpr,
        dead: &mut Vec<LocalId>,
    ) -> Option<Operand> {
        if !self.replaces_own_value(place, value) || !self.is_rebuild(value, 0) {
            return None;
        }
        // The last use of a plain local already moves the collection.
        if place.is_local()
            && self.collection_update(value).is_some()
            && !self.b.func().locals[place.local.index()]
                .ty
                .release_is_observable(&self.ctx.module)
        {
            return None;
        }
        let Some(rebuild) = self.prepare_rebuild(value, true, 0) else {
            return Some(Operand::const_void());
        };
        let stale = if place.is_array_element() {
            let Some(ty) = self.ctx.module.place_ty(self.b.func(), place) else {
                self.emit_internal_error("missing type for array element", value.span);
                return Some(Operand::const_void());
            };
            let copy = self.read_projected_place(place.clone(), ty, None, value.span);
            dead.push(copy);
            Stale::Element {
                slot: place.clone(),
                copy,
                path: Place::local(copy),
            }
        } else {
            Stale::Place(place.clone())
        };
        let out = self.finish_rebuild(rebuild, &[stale], dead);
        Some(Operand::move_local(out))
    }

    /// `receiver.copy(...)` in any other position. Its private snapshot is
    /// the last owner of a collection if the receiver itself is finished.
    pub(super) fn rebuild_struct(&mut self, expr: &HirExpr) -> Option<Operand> {
        struct_copy(expr)?;
        if !self.is_rebuild(expr, 0) {
            return None;
        }
        let Some(rebuild) = self.prepare_rebuild(expr, true, 0) else {
            return Some(Operand::const_void());
        };
        let mut dead = Vec::new();
        let out = self.finish_rebuild(rebuild, &[], &mut dead);
        for local in dead.into_iter().rev() {
            self.release_assignment_snapshot(local, expr.span);
        }
        Some(Operand::move_local(out))
    }

    /// Only the last step can be an array index. Reaching further into an
    /// array of arrays would copy the outer one. A field, an element or a
    /// captured variable is always initialized. Inspect a plain
    /// local only if the value starts from that same local, since any other
    /// one can still be uninitialized.
    fn replaces_own_value(&self, place: &Place, value: &HirExpr) -> bool {
        if !place.is_local() {
            let outer = place.projections.len() - 1;
            return !place.projections[..outer]
                .iter()
                .any(|step| matches!(step, Projection::Index(_)));
        }
        let mut root = value;
        while let HirExprKind::Call {
            receiver: Some(receiver),
            ..
        } = &root.kind
        {
            root = receiver;
        }
        // Inspect the binding. Resolving an unrelated source with local_place
        // would also emit a capture load or a par let join.
        matches!(root.kind, HirExprKind::Local(id)
            if matches!(self.locals.get(&id),
                Some(LocalBinding::Direct(source)) if *source == place.local))
    }

    /// Whether evaluating `expr` includes an update that can reuse storage.
    fn is_rebuild(&mut self, expr: &HirExpr, depth: usize) -> bool {
        if self.collection_update(expr).is_some() {
            return true;
        }
        if let Some(copy) = struct_copy(expr) {
            return copy.args.iter().any(|arg| self.is_rebuild(arg, depth));
        }
        let Some(inlined) = self.inlined_copy(expr, depth) else {
            return false;
        };
        let caller = self.enter_names(&inlined);
        let found = inlined
            .copy
            .args
            .iter()
            .any(|arg| self.is_rebuild(arg, depth + 1));
        self.restore_names(caller);
        found
    }

    /// Updates that never run user code between reading the old collection
    /// and storing the new one. Only then can its slot be empty meanwhile.
    fn collection_update<'e>(
        &mut self,
        expr: &'e HirExpr,
    ) -> Option<(WellKnown, &'e HirExpr, &'e [HirExpr])> {
        let HirExprKind::Call {
            receiver: Some(receiver),
            target: CallTarget::Direct { def_id, .. },
            args,
            ..
        } = &expr.kind
        else {
            return None;
        };
        let method = WellKnown::from_def_id(*def_id)?;
        let quiet = match method {
            WellKnown::ArrayAppendingMethod
            | WellKnown::ArrayAppendingContentsOfMethod
            | WellKnown::ArrayReplacingAtWithMethod
            | WellKnown::ArrayInsertingAtMethod
            | WellKnown::ArrayRemovingAtMethod
            | WellKnown::ArrayRemovingFirstMethod
            | WellKnown::ArrayRemovingLastMethod => true,
            WellKnown::DictInsertingForKeyMethod
            | WellKnown::DictRemovingMethod
            | WellKnown::SetInsertingMethod
            | WellKnown::SetRemovingMethod => {
                let ty = self.lower_ty(&receiver.ty);
                self.edits_quietly(&ty)
            }
            _ => false,
        };
        quiet.then_some((method, &**receiver, args))
    }

    /// The caller can evaluate the body of such a method with its own.
    fn inlined_copy(&self, expr: &HirExpr, depth: usize) -> Option<Inlined<'pkg>> {
        let HirExprKind::Call {
            receiver: Some(receiver),
            target: CallTarget::Direct {
                def_id, type_args, ..
            },
            args,
            ..
        } = &expr.kind
        else {
            return None;
        };
        if depth >= MAX_INLINED || self.ctx.package.runtime_builtins.contains_key(def_id) {
            return None;
        }
        let function = self.ctx.functions.get(def_id).copied()?;
        let owner = self.resolve_ty(&receiver.ty);
        if !matches!(owner, Ty::Struct { .. }) || function.params.len() != args.len() {
            return None;
        }
        let (self_id, copy) = single_copy(function)?;
        let type_args: Vec<Ty> = type_args.iter().map(|ty| self.resolve_ty(ty)).collect();
        let subst = self.ctx.build_fn_subst(function, Some(&owner), &type_args);
        // An ordinary call would also convert an argument to its parameter.
        for (param, arg) in function.params.iter().zip(args) {
            let wanted = self.ctx.resolve_ty(&param.ty, &subst, Some(&owner));
            if wanted.is_noncopyable() || wanted != self.resolve_ty(&arg.ty) {
                return None;
            }
        }
        Some(Inlined {
            function,
            self_id,
            owner,
            subst,
            copy,
        })
    }

    /// Resolve names as the inlined body would. Local IDs repeat between
    /// functions, so replace the whole table.
    fn enter_names(&mut self, inlined: &Inlined<'pkg>) -> Names {
        let locals = &inlined.function.locals;
        let tys = locals
            .iter()
            .map(|local| {
                let owner = Some(&inlined.owner);
                let ty = self.ctx.resolve_ty(&local.ty, &inlined.subst, owner);
                (local.id, ty)
            })
            .collect();
        self.exchange_names(Names {
            subst: inlined.subst.clone(),
            self_ty: Some(inlined.owner.clone()),
            self_id: Some(inlined.self_id),
            locals: HashMap::new(),
            tys,
            meta: locals
                .iter()
                .map(|local| (local.id, local.clone()))
                .collect(),
        })
    }

    fn restore_names(&mut self, caller: Names) {
        self.exchange_names(caller);
    }

    fn exchange_names(&mut self, next: Names) -> Names {
        use std::mem::replace;
        Names {
            subst: replace(&mut self.subst, next.subst),
            self_ty: replace(&mut self.self_ty, next.self_ty),
            self_id: replace(&mut self.self_sema_local, next.self_id),
            locals: replace(&mut self.locals, next.locals),
            tys: replace(&mut self.local_tys, next.tys),
            meta: replace(&mut self.hir_locals_meta, next.meta),
        }
    }

    /// Evaluate all operands in source order. `last` means that nothing else
    /// remains to be evaluated, so an update that can trap may still wait.
    fn prepare_rebuild(&mut self, expr: &HirExpr, last: bool, depth: usize) -> Option<Rebuild> {
        if let Some((method, receiver, args)) = self.collection_update(expr)
            && (last || method != WellKnown::ArrayReplacingAtWithMethod)
        {
            let source = Box::new(self.prepare_rebuild(receiver, args.is_empty(), depth)?);
            let mut values = Vec::with_capacity(args.len());
            for arg in args {
                values.push(self.save_expr(arg)?);
            }
            return Some(Rebuild::Update {
                method,
                source,
                args: values,
                ty: self.resolve_ty(&expr.ty),
                span: expr.span,
            });
        }
        if !self.is_rebuild(expr, depth) {
            return self.save_expr(expr).map(Rebuild::Ready);
        }
        if let Some(copy) = struct_copy(expr) {
            let source = self.save_expr(copy.receiver)?;
            // Read an immutable receiver through its snapshot, so that the
            // snapshot can take over the claims of a receiver not used later.
            let binding = match copy.receiver.kind {
                HirExprKind::Local(id)
                    if self.hir_locals_meta.get(&id).is_some_and(|l| !l.is_var)
                        && matches!(self.locals.get(&id), Some(LocalBinding::Direct(_))) =>
                {
                    let old = self.locals.insert(id, LocalBinding::Direct(source));
                    old.map(|old| (id, old))
                }
                _ => None,
            };
            let rebuild = self.prepare_struct(source, &copy, vec![], last, depth, expr.span);
            if let Some((id, old)) = binding {
                self.locals.insert(id, old);
            }
            return rebuild;
        }
        let HirExprKind::Call {
            receiver: Some(receiver),
            args,
            ..
        } = &expr.kind
        else {
            return self.save_expr(expr).map(Rebuild::Ready);
        };
        let Some(inlined) = self.inlined_copy(expr, depth) else {
            return self.save_expr(expr).map(Rebuild::Ready);
        };
        let source = self.save_expr(receiver)?;
        let mut bound = Vec::with_capacity(args.len());
        for arg in args {
            bound.push(self.save_expr(arg)?);
        }
        let caller = self.enter_names(&inlined);
        self.locals
            .insert(inlined.self_id, LocalBinding::Direct(source));
        for (param, &slot) in inlined.function.params.iter().zip(&bound) {
            self.locals
                .insert(param.local_id, LocalBinding::Direct(slot));
        }
        let rebuild = self.prepare_struct(source, &inlined.copy, bound, last, depth + 1, expr.span);
        self.restore_names(caller);
        rebuild
    }

    fn prepare_struct(
        &mut self,
        source: LocalId,
        copy: &StructCopy<'_>,
        bound: Vec<LocalId>,
        last: bool,
        depth: usize,
        span: Span,
    ) -> Option<Rebuild> {
        let MirType::Struct(id) = self.b.func().locals[source.index()].ty else {
            self.emit_internal_error("struct copy needs a struct receiver", span);
            return None;
        };
        let mut fields = Vec::with_capacity(copy.args.len());
        for (index, (&field, arg)) in copy.supplied.iter().zip(copy.args).enumerate() {
            let last = last && index + 1 == copy.args.len();
            fields.push((field, self.prepare_rebuild(arg, last, depth)?));
        }
        Some(Rebuild::Struct {
            id,
            source,
            fields,
            bound,
            span,
        })
    }

    /// Apply the pending updates. `stale` lists places holding the value this
    /// one replaces. Nothing reads them again before they are overwritten or
    /// released. Nothing here can run user code or leave the function.
    fn finish_rebuild(
        &mut self,
        rebuild: Rebuild,
        stale: &[Stale],
        dead: &mut Vec<LocalId>,
    ) -> LocalId {
        match rebuild {
            Rebuild::Ready(value) => value,
            Rebuild::Update {
                method,
                source,
                args,
                ty,
                span,
            } => {
                let old = self.finish_rebuild(*source, stale, dead);
                dead.extend(self.save_displaced(method, old, &args, span));
                for owner in stale {
                    self.release_stale(owner, old, span);
                }
                let updated = self.apply_update(method, old, &args, &ty, span);
                let ty = self.lower_ty(&ty);
                let out = self.b.new_temp(ty, None, span);
                self.b.assign(out, Rvalue::Use(updated), span);
                out
            }
            Rebuild::Struct {
                id,
                source,
                fields,
                bound,
                span,
            } => {
                let count = self
                    .ctx
                    .module
                    .struct_def(id)
                    .map_or(0, |def| def.fields.len());
                let mut operands: Vec<_> = (0..count)
                    .map(|index| Operand::Copy(Place::local(source).field(index)))
                    .collect();
                for (index, field) in fields {
                    let mut old: Vec<_> = stale.iter().map(|owner| owner.field(index)).collect();
                    old.push(Stale::Place(Place::local(source).field(index)));
                    let value = self.finish_rebuild(field, &old, dead);
                    if let Some(slot) = operands.get_mut(index) {
                        *slot = Operand::move_local(value);
                    }
                }
                let ty = MirType::Struct(id);
                let out = self.b.new_temp(ty, Some("copy_out".into()), span);
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Struct(id),
                        operands,
                    },
                    span,
                );
                dead.extend(bound);
                dead.push(source);
                out
            }
        }
    }

    fn apply_update(
        &mut self,
        method: WellKnown,
        snapshot: LocalId,
        args: &[LocalId],
        ty: &Ty,
        span: Span,
    ) -> Operand {
        let old = Operand::move_local(snapshot);
        let none = Operand::Const(MirConst::NullPtr);
        let (function, args) = match (method, args) {
            (WellKnown::ArrayAppendingMethod, [element]) => {
                let element = Operand::move_local(*element);
                return self.array_append(old, element, ty, span);
            }
            (WellKnown::ArrayAppendingContentsOfMethod, [more]) => {
                return self.array_append_all(old, *more, ty, span);
            }
            (WellKnown::ArrayReplacingAtWithMethod, [at, element]) => {
                return self.array_replace(old, *at, *element, ty, span);
            }
            (WellKnown::ArrayInsertingAtMethod, [element, at]) => {
                let element = Operand::move_local(*element);
                let at = Operand::move_local(*at);
                return self.array_insert(old, element, at, ty, span);
            }
            (WellKnown::ArrayRemovingAtMethod, [at]) => {
                let at = Operand::move_local(*at);
                return self.array_remove(old, at, ty, span);
            }
            (WellKnown::ArrayRemovingFirstMethod, []) => {
                return self.array_remove(old, Operand::const_i64(0), ty, span);
            }
            (WellKnown::ArrayRemovingLastMethod, []) => {
                let last = Operand::move_local(self.array_last_index(snapshot, span));
                return self.array_remove(old, last, ty, span);
            }
            (WellKnown::DictInsertingForKeyMethod, [value, key]) => (
                symbols::RT_DICT_INSERT,
                vec![
                    old,
                    Operand::move_local(*key),
                    Operand::move_local(*value),
                    none,
                ],
            ),
            (WellKnown::DictRemovingMethod, [key]) => (
                symbols::RT_DICT_REMOVE,
                vec![old, Operand::move_local(*key)],
            ),
            (WellKnown::SetInsertingMethod, [element]) => (
                symbols::RT_SET_INSERT,
                vec![old, Operand::move_local(*element), none],
            ),
            (WellKnown::SetRemovingMethod, [element]) => (
                symbols::RT_SET_REMOVE,
                vec![old, Operand::move_local(*element)],
            ),
            _ => {
                self.emit_internal_error("unexpected collection update", span);
                return Operand::const_void();
            }
        };
        let ty = self.lower_ty(ty);
        let updated = self.b.new_temp(ty, None, span);
        self.emit_runtime_call(function, args, Some(Place::local(updated)), span);
        Operand::move_local(updated)
    }

    /// Hashing, equality or dropping a key could run a user method that
    /// observes the field. A displaced value is kept until after the store.
    pub(super) fn edits_quietly(&self, ty: &MirType) -> bool {
        matches!(ty, MirType::Dict(key, _) | MirType::Set(key)
            if uses_runtime_key_ops(key) || self.ctx.derived_keys.contains(&**key))
    }

    /// Take a claim on the value an update is about to displace, if dropping
    /// it could run a user method. The caller releases it after the store.
    pub(super) fn save_displaced(
        &mut self,
        method: WellKnown,
        collection: LocalId,
        args: &[LocalId],
        span: Span,
    ) -> Option<LocalId> {
        let ty = self.b.func().locals[collection.index()].ty.clone();
        if !ty.release_is_observable(&self.ctx.module) {
            return None;
        }
        match (method, args) {
            (WellKnown::ArrayReplacingAtWithMethod, [at, _])
            | (WellKnown::ArrayRemovingAtMethod, [at]) => {
                Some(self.array_element(collection, *at, span))
            }
            (WellKnown::ArrayRemovingFirstMethod, []) => {
                let first = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(first, Rvalue::Use(Operand::const_i64(0)), span);
                Some(self.array_element(collection, first, span))
            }
            (WellKnown::ArrayRemovingLastMethod, []) => {
                let last = self.array_last_index(collection, span);
                Some(self.array_element(collection, last, span))
            }
            (WellKnown::DictInsertingForKeyMethod, [_, key])
            | (WellKnown::DictRemovingMethod, [key]) => {
                Some(self.dict_value(collection, *key, span))
            }
            _ => None,
        }
    }

    /// The value stored for `key`, as an optional with its own claim.
    fn dict_value(&mut self, dict: LocalId, key: LocalId, span: Span) -> LocalId {
        let value = match &self.b.func().locals[dict.index()].ty {
            MirType::Dict(_, value) => (**value).clone(),
            other => other.clone(),
        };
        let optional = MirType::Enum(self.ctx.ensure_optional_mir(&value));
        let found = self.b.new_temp(optional, None, span);
        self.emit_runtime_call(
            symbols::RT_DICT_GET,
            vec![Operand::copy_local(dict), Operand::copy_local(key)],
            Some(Place::local(found)),
            span,
        );
        found
    }

    fn release_stale(&mut self, owner: &Stale, collection: LocalId, span: Span) {
        match owner {
            Stale::Place(place) => self.release_matching_buffer(place, collection, span),
            Stale::Element { slot, copy, path } => {
                self.release_matching_buffer(path, collection, span);
                // Install the element without that collection.
                self.b.assign(
                    slot.clone(),
                    Rvalue::Use(Operand::Copy(Place::local(*copy))),
                    span,
                );
            }
        }
    }

    /// The slot's own reference otherwise forces a full copy on every push.
    /// Only relinquish it if the original collection is still there. In particular,
    /// evaluating the element may have replaced the field or left by `?`.
    /// The saved receiver keeps that buffer alive. No user code or cancellation
    /// can observe the empty slot before the non-suspending update and store.
    /// Any other snapshots or pins still force ordinary copy-on-write.
    fn release_matching_buffer(&mut self, place: &Place, snapshot: LocalId, span: Span) {
        let same = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            same,
            Rvalue::SameBuffer(place.clone(), Place::local(snapshot)),
            span,
        );
        let release = self.b.new_block();
        let push = self.b.new_block();
        self.b
            .switch_int(Operand::move_local(same), vec![(1, release)], push, span);
        self.b.switch_to_block(release);
        self.clear_buffer(place, snapshot, span);
        self.b.goto(push, span);
        self.b.switch_to_block(push);
    }

    pub(super) fn clear_buffer(&mut self, place: &Place, snapshot: LocalId, span: Span) {
        let ty = self.b.func().locals[snapshot.index()].ty.clone();
        self.b.assign(
            place.clone(),
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(ty))),
            span,
        );
    }
}
