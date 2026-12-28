//! Work that runs while the task holds a mutex or a permit.

use finch_abi::prelude_cases::PermitAttemptCase;
use finch_abi::symbols::*;
use finch_diagnostics::Span;
use finch_sema::{CallTarget, HirExpr, HirExprKind, HirParam, Ty, WellKnown};

use super::super::closures::needs_no_object;
use super::super::fn_lower::{FnLowerer, LocalBinding};
use super::super::owners::{Held, Owner};
use super::super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use super::reads;
use crate::builder::{AcquireSpec, MirBuilder, ScopedBodyTargets, ScopedSpec};
use crate::ir::{AggregateKind, BlockId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

/// The runtime calls around the work, both with the same arguments. A task
/// that already owns the permit does not acquire it.
struct Guard {
    acquire: Option<&'static str>,
    release: &'static str,
    args: Vec<Operand>,
    /// Whether the work calls a closure, which can fail.
    fallible: bool,
}

/// A mutex is an object with the value as its field. The lock is in front of
/// it, where only the runtime uses it.
fn guarded(mutex: LocalId) -> Place {
    Place::local(mutex).class_field(0)
}

fn mutex_guard(mutex: LocalId, fallible: bool) -> Guard {
    Guard {
        acquire: Some(RT_MUTEX_LOCK),
        release: RT_MUTEX_UNLOCK,
        args: vec![Operand::copy_local(mutex)],
        fallible,
    }
}

/// Store a new value. Other tasks can read it as soon as the lock is free, so
/// count its owners atomically from here on.
fn publish(b: &mut MirBuilder, mutex: LocalId, value: Place, counted: bool, span: Span) {
    if counted {
        b.make_shared(value.clone(), span);
    }
    let value = if value.is_local() {
        Operand::Move(value)
    } else {
        Operand::Copy(value)
    };
    b.set(guarded(mutex), value, span);
}

/// What to call under the locks, and what it takes after the guarded values.
struct Work {
    callee: MirCallee,
    rest: Vec<Operand>,
}

/// Call the work in the body of a guard and continue at `next`.
fn call_work(
    b: &mut MirBuilder,
    work: Work,
    mut args: Vec<Operand>,
    dest: Option<LocalId>,
    next: BlockId,
    exits: &ScopedBodyTargets,
    span: Span,
) {
    args.extend(work.rest);
    b.call(
        work.callee,
        args,
        dest.map(Place::local),
        next,
        Some(exits.err_block),
        Some(exits.cancel_block),
        false,
        span,
    );
}

impl FnLowerer<'_, '_> {
    /// Release on every way out of `body`, which stores its result and
    /// continues at `ok_block`.
    fn hold(
        &mut self,
        guard: Guard,
        result: &MirType,
        span: Span,
        body: impl FnOnce(&mut MirBuilder, ScopedBodyTargets),
    ) -> Operand {
        let Guard {
            acquire,
            release,
            args,
            fallible,
        } = guard;
        let spec = ScopedSpec {
            acquire: acquire.map(|symbol| AcquireSpec {
                callee: MirCallee::runtime(symbol),
                args: args.clone(),
                resource_ty: MirType::Void,
                commits_grant: true,
            }),
            result_ty: result.clone(),
            child_scope_local: None,
            outer_cancel: Some(self.make_cancel_block(span)),
            outer_err: (fallible.then(|| self.scoped_error_target(span))).flatten(),
            span,
        };
        let scoped = self.b.lower_scoped(
            spec,
            |b, _, exits| body(b, exits),
            |b, _| b.call_next(MirCallee::runtime(release), args.clone(), None, span),
        );
        if result.is_void() {
            Operand::const_void()
        } else {
            Operand::move_local(scoped.result_local)
        }
    }

    fn save_mutex(&mut self, value: Operand, ty: &Ty, span: Span) -> (LocalId, MirType) {
        let state = self.guarded_type(ty);
        let ty = self.ctx.lower_ty(ty);
        (self.b.save(value, ty, span), state)
    }

    fn guarded_type(&mut self, mutex: &Ty) -> MirType {
        match mutex {
            Ty::Opaque { args, .. } => args.first().map(|ty| self.ctx.lower_ty(ty)),
            _ => None,
        }
        .unwrap_or(MirType::Void)
    }

    pub(super) fn lower_mutex_init(&mut self, value: &HirExpr, span: Span) -> Option<Operand> {
        let ty = self.resolve_ty(&value.ty);
        let value = self.eval(value)?;
        let class = self.ctx.ensure_mutex_box_class(&ty);
        let mutex = self.allocate(class, vec![value], span);
        let mutex = self.b.save(mutex, MirType::Class(class), span);
        let args = vec![Operand::copy_local(mutex)];
        self.b
            .call_next(MirCallee::runtime(RT_MUTEX_INIT), args, None, span);
        Some(Operand::move_local(mutex))
    }

    pub(super) fn lower_mutex_method(
        &mut self,
        wk: WellKnown,
        (value, ty): (Operand, Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let (mutex, state) = self.save_mutex(value, &ty, span);
        if wk == WellKnown::MutexReadMethod {
            return Some(
                self.hold(mutex_guard(mutex, false), &state, span, |b, exits| {
                    b.set(exits.result_local, Operand::Copy(guarded(mutex)), span);
                    b.goto(exits.ok_block, span);
                }),
            );
        }
        let work = args.first()?;
        if wk == WellKnown::MutexWithLockMethod {
            let guard = mutex_guard(mutex, true);
            return self.replace_locked(guard, &[(mutex, state)], work, ret_ty, span);
        }
        self.lower_mutex_update(mutex, state, work, true, span)
    }

    /// `update` returns the value that it replaced. If nobody uses that one,
    /// the new value can take over its storage.
    fn lower_mutex_update(
        &mut self,
        mutex: LocalId,
        state: MirType,
        work: &HirExpr,
        returns_old: bool,
        span: Span,
    ) -> Option<Operand> {
        let replaced = (!returns_old).then(|| (mutex, state.clone()));
        let work = self.save_work(work, replaced.as_slice(), false)?;
        let counted = state.needs_arc(&self.ctx.module);
        let result = if returns_old {
            state.clone()
        } else {
            MirType::Void
        };
        Some(
            self.hold(mutex_guard(mutex, true), &result, span, |b, exits| {
                let old = b.save(Operand::Copy(guarded(mutex)), state.clone(), span);
                let new = b.new_temp(state, None, span);
                let next = b.new_block();
                let value = if returns_old {
                    Operand::copy_local(old)
                } else {
                    Operand::move_local(old)
                };
                call_work(b, work, vec![value], Some(new), next, &exits, span);
                b.switch_to_block(next);
                publish(b, mutex, Place::local(new), counted, span);
                if returns_old {
                    b.set(exits.result_local, Operand::move_local(old), span);
                }
                b.goto(exits.ok_block, span);
            }),
        )
    }

    /// Lower a call of `update` whose result nobody uses. Returns false for
    /// any other expression, and if the old value has to be kept anyway.
    pub(in super::super) fn lower_discarded_update(&mut self, call: &HirExpr) -> bool {
        let HirExprKind::Call {
            receiver: Some(receiver),
            target: CallTarget::Direct { def_id, .. },
            args,
            ..
        } = &call.kind
        else {
            return false;
        };
        let [work] = args.as_slice() else {
            return false;
        };
        if WellKnown::from_def_id(*def_id) != Some(WellKnown::MutexUpdateMethod)
            || !matches!(work.kind, HirExprKind::Closure { .. })
        {
            return false;
        }
        let ty = self.resolve_ty(&receiver.ty);
        // The old value is released after the unlock, where a `drop` method
        // can use the mutex again. An update in place releases parts of it
        // earlier.
        let state = self.guarded_type(&ty);
        if !state.needs_arc(&self.ctx.module) || state.release_runs_a_method(&self.ctx.module) {
            return false;
        }
        if let Some(value) = self.eval_before(receiver, args) {
            let (mutex, state) = self.save_mutex(value, &ty, call.span);
            self.lower_mutex_update(mutex, state, work, false, call.span);
        }
        true
    }

    pub(super) fn lower_with_locks(
        &mut self,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let (work, mutexes) = args.split_last()?;
        let mut saved = Vec::with_capacity(mutexes.len());
        for mutex in mutexes {
            let value = self.eval(mutex)?;
            let ty = self.resolve_ty(&mutex.ty);
            saved.push(self.save_mutex(value, &ty, mutex.span));
        }
        // The runtime takes the locks in the order of their numbers. The list
        // has no claims, so the saved ones have to outlive the locks.
        let addresses = saved.iter().map(|(mutex, _)| {
            let mutex = vec![Operand::copy_local(*mutex)];
            let address = self
                .b
                .runtime_value(RT_MUTEX_ADDRESS, mutex, MirType::RawPtr, span);
            Operand::move_local(address)
        });
        let locks = Rvalue::Aggregate {
            operands: addresses.collect(),
            kind: AggregateKind::Array(MirType::RawPtr),
        };
        let locks = self.b.compute(MirType::array(MirType::RawPtr), locks, span);
        let guard = Guard {
            acquire: Some(RT_MUTEX_LOCK_MULTI),
            release: RT_MUTEX_UNLOCK_MULTI,
            args: vec![
                Operand::copy_local(locks),
                Operand::const_i64(saved.len() as i64),
            ],
            fallible: true,
        };
        self.replace_locked(guard, &saved, work, ret_ty, span)
    }

    /// Evaluate the closure to call under the locks. One written in place needs
    /// no object. It also gets the mutexes, so that an update in its result can
    /// take the guarded value. The caller stores the result before it releases
    /// the locks.
    fn save_work(
        &mut self,
        work: &HirExpr,
        mutexes: &[(LocalId, MirType)],
        replies: bool,
    ) -> Option<Work> {
        let closure = |work| MirCallee::Closure(Place::local(work));
        if !matches!(work.kind, HirExprKind::Closure { .. }) {
            return Some(Work {
                callee: closure(self.save_expr(work)?),
                rest: Vec::new(),
            });
        }
        let reuses = |(_, state): &(_, MirType)| state.needs_arc(&self.ctx.module);
        let mutexes = if mutexes.iter().any(reuses) {
            mutexes
        } else {
            &[]
        };
        let locals = &self.b.func().locals;
        let held: Vec<_> = mutexes
            .iter()
            .map(|(mutex, _)| locals[mutex.index()].ty.clone())
            .collect();
        let mutexes = mutexes.iter().map(|(mutex, _)| Operand::copy_local(*mutex));
        let mut rest: Vec<_> = mutexes.collect();
        let known = Held {
            mutexes: held.clone(),
            replies,
        };
        if let Some((function, captures)) = self.lower_called_closure(work, &known) {
            rest.extend(captures);
            return self.is_live().then_some(Work {
                callee: MirCallee::Direct(function),
                rest,
            });
        }
        self.held = Some(known);
        let value = self.lower_expr(work);
        let mut ty = self.lower_ty(&work.ty);
        if let MirType::Closure { params, .. } = &mut ty {
            params.extend(held);
        }
        let callee = closure(self.b.save(value, ty, work.span));
        Some(Work { callee, rest })
    }

    /// Name the storage that the result of a closure under locks replaces. The
    /// mutexes follow the guarded values in its parameters, from `first` on.
    pub(in super::super) fn own_held_values(
        &mut self,
        params: &[HirParam],
        first: usize,
        held: &Held,
    ) {
        let count = held.mutexes.len();
        let states: Vec<_> = params
            .iter()
            .take(count)
            .map(|param| self.lower_ty(&param.ty))
            .collect();
        for (index, param) in params.iter().enumerate().take(count) {
            let mutex = LocalId::new((first + index) as u32);
            let own = self.keeps_value(param);
            // A value can move to another mutex of the same type.
            for (part, _) in states
                .iter()
                .enumerate()
                .filter(|(_, state)| **state == states[index])
            {
                let part = match count {
                    _ if !held.replies => Vec::new(),
                    1 => vec![0],
                    _ => vec![0, part],
                };
                let places = std::iter::once(guarded(mutex)).chain(own.map(Place::local));
                self.result_owners
                    .extend(places.map(|place| Owner::of_result(part.clone(), place)));
            }
            self.held_values.extend(own);
        }
    }

    /// The slot of a parameter that has its value until the closure returns.
    fn keeps_value(&self, param: &HirParam) -> Option<LocalId> {
        let assigned = self
            .hir_locals_meta
            .get(&param.local_id)
            .is_none_or(|local| local.cell_rebindings.is_some());
        match self.locals.get(&param.local_id) {
            Some(&LocalBinding::Direct(slot)) if !assigned => Some(slot),
            _ => None,
        }
    }

    /// Call `work` with the guarded values. It returns their replacements,
    /// as a tuple if there are several, and a reply. If it always returns the
    /// values as they were, only the reply comes back and nothing is stored.
    fn replace_locked(
        &mut self,
        guard: Guard,
        mutexes: &[(LocalId, MirType)],
        work: &HirExpr,
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let reply = self.lower_ty(ret_ty);
        let values = |b: &mut MirBuilder| {
            let value = |(mutex, state): &(LocalId, MirType)| {
                let value = Operand::Copy(guarded(*mutex));
                Operand::move_local(b.save(value, state.clone(), span))
            };
            mutexes.iter().map(value).collect::<Vec<_>>()
        };
        if needs_no_object(work)
            && let Some(only) = reads::reply_only(work)
        {
            let work = self.save_work(&only, &[], false)?;
            return Some(self.hold(guard, &reply, span, |b, exits| {
                let args = values(b);
                let dest = (!reply.is_void()).then_some(exits.result_local);
                call_work(b, work, args, dest, exits.ok_block, &exits, span);
            }));
        }
        let work = self.save_work(work, mutexes, true)?;
        let states: Vec<_> = mutexes.iter().map(|(_, state)| state.clone()).collect();
        let counted: Vec<_> = states
            .iter()
            .map(|state| state.needs_arc(&self.ctx.module))
            .collect();
        let replacements = match states.as_slice() {
            [state] => state.clone(),
            _ => MirType::Tuple(states),
        };
        let returned = MirType::Tuple(vec![replacements, reply.clone()]);
        Some(self.hold(guard, &reply, span, |b, exits| {
            let args = values(b);
            let returned = b.new_temp(returned, None, span);
            let next = b.new_block();
            call_work(b, work, args, Some(returned), next, &exits, span);
            b.switch_to_block(next);
            let replacements = Place::local(returned).field(0);
            for (i, ((mutex, _), counted)) in mutexes.iter().zip(counted).enumerate() {
                let value = match mutexes {
                    [_] => replacements.clone(),
                    _ => replacements.clone().field(i),
                };
                publish(b, *mutex, value, counted, span);
            }
            if !reply.is_void() {
                b.set(exits.result_local, Operand::field(returned, 1), span);
            }
            // A claim that stays behind would make the next update copy.
            b.storage_dead(returned, span);
            b.goto(exits.ok_block, span);
        }))
    }

    pub(super) fn lower_try_acquire(
        &mut self,
        permits: Operand,
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let granted =
            self.b
                .runtime_value(RT_SEMAPHORE_TRY_ACQUIRE, vec![permits], MirType::u8(), span);
        let ty = self.lower_ty(ret_ty);
        let MirType::Enum(id) = ty else {
            self.emit_internal_error("expected an enum for the outcome", span);
            return None;
        };
        let (yes, no) = (PermitAttemptCase::Granted, PermitAttemptCase::Busy);
        let (yes, no) = (yes.tag(), no.tag());
        let out = self.b.new_temp(ty, None, span);
        let blocks = self.b.fork(granted, span);
        let outcome = |tag| Rvalue::variant(id, tag, Vec::new());
        self.b
            .choose(out, blocks, (outcome(yes), outcome(no)), span);
        Some(Operand::move_local(out))
    }

    pub(super) fn lower_with_permit(
        &mut self,
        wk: WellKnown,
        (value, ty): (Operand, Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let ty = self.ctx.lower_ty(&ty);
        let permits = self.b.save(value, ty, span);
        let (work, limit) = args.split_last()?;
        let limit = match limit.first() {
            Some(limit) => {
                let duration = self.eval(limit)?;
                let millis = self.milliseconds(wk, 0, duration, limit);
                Some(self.b.save(millis, MirType::i64(), limit.span))
            }
            None => None,
        };
        let work = self.save_work(work, &[], false)?;
        let args = vec![Operand::copy_local(permits)];
        let run = |b: &mut MirBuilder, result: &MirType, exits: ScopedBodyTargets| {
            let dest = (!result.is_void()).then_some(exits.result_local);
            call_work(b, work, Vec::new(), dest, exits.ok_block, &exits, span);
        };
        let result = self.lower_ty(ret_ty);
        if wk == WellKnown::SemaphoreWithPermitMethod {
            let guard = Guard {
                acquire: Some(RT_SEMAPHORE_ACQUIRE),
                release: RT_SEMAPHORE_RELEASE,
                args,
                fallible: true,
            };
            return Some(self.hold(guard, &result, span, |b, exits| run(b, &result, exits)));
        }

        let (MirType::Enum(optional), Ty::Optional(value)) = (&result, self.resolve_ty(ret_ty))
        else {
            self.emit_internal_error("expected an optional result", span);
            return None;
        };
        let optional = *optional;
        let value = self.ctx.lower_ty(&value);
        let out = self.b.new_temp(result, None, span);
        let mut attempt = args.clone();
        attempt.extend(limit.map(Operand::copy_local));
        let symbol = match limit {
            Some(_) => RT_SEMAPHORE_ACQUIRE_WITHIN,
            None => RT_SEMAPHORE_TRY_ACQUIRE,
        };
        let granted = self.b.runtime_value(symbol, attempt, MirType::u8(), span);
        let (granted, busy) = self.b.fork(granted, span);
        let done = self.b.new_block();
        self.b.switch_to_block(busy);
        if limit.is_some() {
            // Cancellation can also end the wait. It must not look like `nil`.
            let late = self.b.new_block();
            let cancel = self.make_cancel_block(span);
            self.b.poll_or_cancel(late, Some(cancel), span);
            self.b.switch_to_block(late);
        }
        self.b
            .set_variant(out, optional, OPT_NONE_TAG, Vec::new(), span);
        self.b.goto(done, span);
        self.b.switch_to_block(granted);
        let guard = Guard {
            acquire: None,
            release: RT_SEMAPHORE_RELEASE,
            args,
            fallible: true,
        };
        let value = self.hold(guard, &value, span, |b, exits| run(b, &value, exits));
        self.b
            .set_variant(out, optional, OPT_SOME_TAG, vec![value], span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        Some(Operand::move_local(out))
    }
}
