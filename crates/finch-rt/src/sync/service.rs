//! `Service<State>` actor mailbox with per-call typed reply slots, fallible
//! startup + retry, self-call rejection, and `.unavailable` / `.closed` /
//! `.outcomeUnknown` shutdown semantics (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`, `guide/src/stdlib/sync.md`,
//! historical design archive: `book/plan.md` lines 517–588).

use std::collections::VecDeque;
use std::sync::atomic::AtomicPtr;
use std::sync::{Arc, Mutex, MutexGuard};

use finch_abi::prelude_cases::ServiceErrorCase;
use finch_abi::{CallStatus, ObjHeader};

use crate::arc::header::rt_rc_dec_acyclic;
use crate::arc::rt_handle::{HandleDesc, handle_ref, module_handle, new_handle};
use crate::scope::owned_par::Pack;
use crate::scope::scope::{RawPayload, RtScope, Scope};
use crate::stream::elem_box::ElemBox;

#[cfg(test)]
mod tests;
mod typed;
use crate::sync::bridge::{CancelMaskGuard, Interruption, TaskId, WaiterHandle, scheduler_hooks};
#[cfg(any(kani, feature = "kani-check"))]
pub(crate) use typed::take_factory_payload;
pub use typed::{rt_service_call_closure, rt_service_serve_closure};

/// Default bounded mailbox capacity for a [`Service<State>`].
pub const DEFAULT_MAILBOX_CAPACITY: usize = 64;

/// Failure reasons returned by [`Service::call`] (`guide/src/stdlib/sync.md#servicestate-structured-actors`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceError {
    /// Service is not yet ready, duplicate start was rejected, or owner
    /// attempted a synchronous self-call.
    Unavailable,
    /// Service shut down before this request was dispatched (0 invocations).
    Closed,
    /// Service shut down **after** this request was dispatched to the owner
    /// but **before** a reply was published (`guide/src/stdlib/sync.md#error-types`).
    OutcomeUnknown,
}

/// Startup failure returned by [`Service::serve`] (`guide/src/stdlib/sync.md#servicestate-structured-actors`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupError<E> {
    /// Handle was already claimed, scope was closed, or shutdown won before
    /// readiness.
    Service(ServiceError),
    /// The factory closure returned `Err(e)`; the failed owner has been joined
    /// and the handle returned to `Idle` for retry.
    Initialization(E),
}

/// Complete outcome of [`Service::call`], keeping caller interruption distinct
/// from [`ServiceError`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCallError {
    Service(ServiceError),
    Interrupted(Interruption),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceLifecycle {
    Idle,
    Starting { owner_task_id: Option<TaskId> },
    Running { owner_task_id: TaskId },
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotPhase {
    Queued,
    Dispatched,
}

/// Type-erased control interface on a per-call reply slot so the mailbox can
/// atomically transition queued/in-flight slots on shutdown under
/// `ServiceInner.lock` -> `slot.lock` order without knowing `R`.
trait SlotControl: Send + Sync {
    fn mark_dispatched(&self);
    /// Marks a queued (not yet dispatched) slot as `Closed` if still pending,
    /// returning any waiter to wake.
    fn close_before_dispatch(&self) -> Option<WaiterHandle>;
    /// Marks a dispatched (in-flight) slot as `OutcomeUnknown` if still pending
    /// (preserving any already-published reply!), returning any waiter to wake.
    fn close_after_dispatch(&self) -> Option<WaiterHandle>;
    /// Returns `true` if the caller abandoned this slot before dispatch.
    fn is_abandoned(&self) -> bool;
}

/// One owner, one waiting caller. Scope shutdown and the factory race to
/// publish a result. The caller can abandon the wait even after publication.
struct StartupSlot<E> {
    result: Option<Result<(), StartupError<E>>>,
    waiter: Option<WaiterHandle>,
}

impl<E> StartupSlot<E> {
    fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            result: None,
            waiter: None,
        }))
    }

    fn publish(slot: &Mutex<Self>, result: Result<(), StartupError<E>>) {
        let wake = {
            let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
            if st.result.is_some() {
                // The unclaimed error, if any, drops after unlocking.
                return;
            }
            st.result = Some(result);
            st.waiter.take()
        };
        if let Some(waiter) = wake {
            scheduler_hooks().wake_waiter(&waiter);
        }
    }

    /// None means the caller was interrupted. Leave a terminal value so the
    /// cancellation hook cannot retain a late error until its scope exits.
    fn wait(slot: &Mutex<Self>) -> Option<Result<(), StartupError<E>>> {
        let hooks = scheduler_hooks();
        loop {
            let waiter = {
                let mut st = slot.lock().unwrap_or_else(|e| e.into_inner());
                let interrupted = hooks.check_interruption().is_some();
                if interrupted || st.result.is_some() {
                    let result = st
                        .result
                        .replace(Err(StartupError::Service(ServiceError::Closed)));
                    drop(st);
                    return if interrupted { None } else { result };
                }
                let waiter = hooks.create_waiter();
                st.waiter = Some(waiter);
                waiter
            };
            let _ = hooks.park_waiter(&waiter, true);
            hooks.retire_waiter(&waiter);
            slot.lock().unwrap_or_else(|e| e.into_inner()).waiter = None;
        }
    }
}

enum ReplySlotOutcome<R> {
    Pending,
    Replied(Option<R>),
    Closed,
    OutcomeUnknown,
    Abandoned,
}

struct ReplySlotState<R> {
    phase: SlotPhase,
    outcome: ReplySlotOutcome<R>,
    waiter: Option<WaiterHandle>,
}

struct ReplySlot<R> {
    state: Mutex<ReplySlotState<R>>,
}

impl<R: Send + 'static> ReplySlot<R> {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ReplySlotState {
                phase: SlotPhase::Queued,
                outcome: ReplySlotOutcome::Pending,
                waiter: None,
            }),
        })
    }

    /// Publishes `reply` under `ServiceInner.lock` -> `slot.state` order.
    ///
    /// Returns `(waiter_to_wake, late_reply_to_drop_outside_lock)`.
    fn publish(&self, reply: R) -> (Option<WaiterHandle>, Option<R>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match st.outcome {
            ReplySlotOutcome::Pending => {
                st.outcome = ReplySlotOutcome::Replied(Some(reply));
                (st.waiter.take(), None)
            }
            ReplySlotOutcome::Abandoned
            | ReplySlotOutcome::OutcomeUnknown
            | ReplySlotOutcome::Closed
            | ReplySlotOutcome::Replied(_) => (None, Some(reply)),
        }
    }
}

impl<R: Send + 'static> SlotControl for ReplySlot<R> {
    fn mark_dispatched(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.phase = SlotPhase::Dispatched;
    }

    fn close_before_dispatch(&self) -> Option<WaiterHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(st.outcome, ReplySlotOutcome::Pending) {
            st.outcome = ReplySlotOutcome::Closed;
            st.waiter.take()
        } else {
            None
        }
    }

    fn close_after_dispatch(&self) -> Option<WaiterHandle> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        // Preserve already-published reply (`guide/src/stdlib/sync.md#error-types`).
        if matches!(st.outcome, ReplySlotOutcome::Pending) {
            st.outcome = ReplySlotOutcome::OutcomeUnknown;
            st.waiter.take()
        } else {
            None
        }
    }

    fn is_abandoned(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        matches!(st.outcome, ReplySlotOutcome::Abandoned)
    }
}

type OwnerJob<State> = Box<dyn FnOnce(&mut State) -> Option<WaiterHandle> + Send + 'static>;

struct MailboxEntry<State> {
    entry_id: u64,
    slot: Arc<dyn SlotControl>,
    /// Runs `work(&mut state)` on the owner task, then publishes the reply to
    /// the typed `ReplySlot<R>` under `ServiceInner.lock` (dropping any late
    /// reply outside the lock) and returns any caller waiter to wake.
    job: OwnerJob<State>,
}

struct ServiceInner<State> {
    capacity: usize,
    lifecycle: ServiceLifecycle,
    start_generation: u64,
    next_entry_id: u64,
    queue: VecDeque<MailboxEntry<State>>,
    capacity_waiters: VecDeque<WaiterHandle>,
    in_flight: Option<Arc<dyn SlotControl>>,
    owner_waiter: Option<WaiterHandle>,
}

impl<State> ServiceInner<State> {
    // The oldest waiter keeps the next place until it admits its request or
    // withdraws. Popping on wake would let a cancelled waiter strand the rest.
    fn next_waiter(&self) -> Option<WaiterHandle> {
        if self.queue.len() < self.capacity {
            self.capacity_waiters.front().copied()
        } else {
            None
        }
    }
}

/// Actor-style service handle (`Service<State>`) backed by a bounded mailbox
/// and per-call typed reply slots (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`, `guide/src/stdlib/sync.md`).
///
/// Cloning the handle produces an alias to the same mailbox. `Service<State>`
/// is `Send + Sync` even when `State` is `!Send` (a task-local class), because
/// `State` is constructed and held exclusively on its owner task!
pub struct Service<State: 'static> {
    inner: Arc<Mutex<ServiceInner<State>>>,
}

impl<State: 'static> Clone for Service<State> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<State: 'static> Default for Service<State> {
    fn default() -> Self {
        Self::new()
    }
}

impl<State: 'static> Service<State> {
    /// Creates a new idle service handle with [`DEFAULT_MAILBOX_CAPACITY`].
    /// Creating a handle starts no task.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_MAILBOX_CAPACITY)
    }

    /// Creates a new idle service handle with an explicit bounded mailbox
    /// capacity (must be `>= 1`).
    pub fn with_capacity(capacity: usize) -> Self {
        assert!(capacity > 0, "Service mailbox capacity must be positive");
        Self {
            inner: Arc::new(Mutex::new(ServiceInner {
                capacity,
                lifecycle: ServiceLifecycle::Idle,
                start_generation: 0,
                next_entry_id: 1,
                // Capacity limits admission. Allocate only when the first
                // request arrives so idle and failed services stay small.
                queue: VecDeque::new(),
                capacity_waiters: VecDeque::new(),
                in_flight: None,
                owner_waiter: None,
            })),
        }
    }

    /// Returns `true` if the service is currently running and accepting calls.
    pub fn is_running(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(st.lifecycle, ServiceLifecycle::Running { .. })
    }

    /// Returns `true` if the service has been permanently closed.
    pub fn is_closed(&self) -> bool {
        let st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        matches!(st.lifecycle, ServiceLifecycle::Closed)
    }

    /// Starts the service owner inside `scope`, running `make_state` on the
    /// owner task and waiting until the owner is ready (`scope.serve(handle)`).
    ///
    /// - Duplicate start returns `Err(StartupError::Service(ServiceError::Unavailable))`
    ///   (or `Closed` if already closed) **without** invoking `make_state`.
    /// - If `make_state` returns `Err(e)`, joins the failed owner task first,
    ///   resets the handle back to `Idle` for retry, and returns
    ///   `Err(StartupError::Initialization(e))`.
    /// - If shutdown/scope exit races with a successful `make_state`, drops the
    ///   newly constructed `State` once on the owner task without accepting work.
    pub fn serve<E, F>(&self, scope: &Arc<Scope>, make_state: F) -> Result<(), StartupError<E>>
    where
        E: Send + 'static,
        F: FnOnce() -> Result<State, E> + Send + 'static,
    {
        if scheduler_hooks().check_interruption().is_some() {
            return Err(StartupError::Service(ServiceError::Closed));
        }

        // Claim handle atomically (`Idle -> Starting`) BEFORE spawning or running factory.
        let my_gen = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            match st.lifecycle {
                ServiceLifecycle::Idle => {
                    st.start_generation = st.start_generation.wrapping_add(1).max(1);
                    st.lifecycle = ServiceLifecycle::Starting {
                        owner_task_id: None,
                    };
                    st.start_generation
                }
                ServiceLifecycle::Starting { .. } | ServiceLifecycle::Running { .. } => {
                    drop(st);
                    drop(make_state);
                    return Err(StartupError::Service(ServiceError::Unavailable));
                }
                ServiceLifecycle::Closed => {
                    drop(st);
                    drop(make_state);
                    return Err(StartupError::Service(ServiceError::Closed));
                }
            }
        };

        let ready = StartupSlot::new();

        // Register a generation-scoped cancel hook so scope exit immediately
        // closes admission and marks any in-flight call `.outcomeUnknown` —
        // while a stale hook from a failed startup attempt can never close a
        // subsequent retried `serve` in another scope!
        let service_for_hook = self.clone();
        let ready_for_hook = Arc::clone(&ready);
        scope.register_on_cancel(Arc::new(move || {
            service_for_hook.close_if_generation(my_gen);
            StartupSlot::publish(
                &ready_for_hook,
                Err(StartupError::Service(ServiceError::Closed)),
            );
        }));

        let service_for_owner = self.clone();
        let ready_for_owner = Arc::clone(&ready);
        let owner_handle = scope.spawn(move |ctx| {
            let owner_tid = ctx.task_id();
            // Any task with a handle may close the service.
            let _external_wake = crate::sync::actor::waits::interruptible();
            {
                let mut st = service_for_owner
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if st.start_generation != my_gen
                    || !matches!(st.lifecycle, ServiceLifecycle::Starting { .. })
                    || ctx.is_cancelled()
                {
                    drop(st);
                    service_for_owner.close_if_generation(my_gen);
                    StartupSlot::publish(
                        &ready_for_owner,
                        Err(StartupError::Service(ServiceError::Closed)),
                    );
                    return;
                }
                st.lifecycle = ServiceLifecycle::Starting {
                    owner_task_id: Some(owner_tid),
                };
            }

            let mut state = match make_state() {
                Ok(s) => s,
                Err(init_err) => {
                    StartupSlot::publish(
                        &ready_for_owner,
                        Err(StartupError::Initialization(init_err)),
                    );
                    return;
                }
            };

            // Race transition to `Running` against shutdown/cancellation.
            let transitioned = {
                let mut st = service_for_owner
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if st.start_generation != my_gen
                    || matches!(st.lifecycle, ServiceLifecycle::Closed)
                    || ctx.is_cancelled()
                {
                    if st.start_generation == my_gen {
                        st.lifecycle = ServiceLifecycle::Closed;
                    }
                    false
                } else {
                    st.lifecycle = ServiceLifecycle::Running {
                        owner_task_id: owner_tid,
                    };
                    true
                }
            };

            if !transitioned {
                // Shutdown won before readiness: drop newly opened `state`
                // exactly once on the owner task without accepting any work!
                drop(state);
                StartupSlot::publish(
                    &ready_for_owner,
                    Err(StartupError::Service(ServiceError::Closed)),
                );
                return;
            }

            StartupSlot::publish(&ready_for_owner, Ok(()));

            // Owner mailbox dispatch loop.
            let hooks = scheduler_hooks();
            loop {
                enum NextAction<State> {
                    Run(OwnerJob<State>, Option<WaiterHandle>),
                    Park(WaiterHandle),
                    Stop,
                }

                let action = {
                    let mut st = service_for_owner
                        .inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());

                    // Find next non-abandoned queued entry.
                    let mut next_entry = None;
                    while let Some(entry) = st.queue.pop_front() {
                        if !entry.slot.is_abandoned() {
                            next_entry = Some(entry);
                            break;
                        }
                    }

                    if let Some(entry) = next_entry {
                        if matches!(st.lifecycle, ServiceLifecycle::Closed) || ctx.is_cancelled() {
                            // Scope/service closed before dispatch: close this
                            // entry as `.closed` (0 invocations).
                            let wake = entry.slot.close_before_dispatch();
                            drop(st);
                            if let Some(w) = wake {
                                hooks.wake_waiter(&w);
                            }
                            drop(entry);
                            break;
                        }
                        entry.slot.mark_dispatched();
                        st.in_flight = Some(Arc::clone(&entry.slot));
                        let cap_wake = st.next_waiter();
                        let job = entry.job;
                        NextAction::Run(job, cap_wake)
                    } else if matches!(st.lifecycle, ServiceLifecycle::Closed) || ctx.is_cancelled()
                    {
                        NextAction::Stop
                    } else {
                        let w = hooks.create_waiter();
                        st.owner_waiter = Some(w);
                        NextAction::Park(w)
                    }
                };

                match action {
                    NextAction::Run(job, cap_wake) => {
                        if let Some(w) = cap_wake {
                            hooks.wake_waiter(&w);
                        }
                        // Execute closure on owner task with NO mailbox lock held!
                        let reply_wake = job(&mut state);
                        if let Some(w) = reply_wake {
                            hooks.wake_waiter(&w);
                        }
                    }
                    NextAction::Park(waiter) => {
                        let _ = hooks.park_waiter(&waiter, /* respect_cancel = */ true);
                        hooks.retire_waiter(&waiter);
                        let mut st = service_for_owner
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if st.owner_waiter == Some(waiter) {
                            st.owner_waiter = None;
                        }
                    }
                    NextAction::Stop => break,
                }
            }

            // Ensure this generation is closed and drop `state` on the owner task.
            service_for_owner.close_if_generation(my_gen);
            drop(state);
        });

        let Some(owner_handle) = owner_handle else {
            // Scope admission was already closed!
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.start_generation == my_gen
                && matches!(st.lifecycle, ServiceLifecycle::Starting { .. })
            {
                st.start_generation = st.start_generation.wrapping_add(1).max(1);
                st.lifecycle = ServiceLifecycle::Idle;
            }
            return Err(StartupError::Service(ServiceError::Closed));
        };

        let Some(outcome) = StartupSlot::wait(&ready) else {
            // Cancellation of the waiting caller also stops an owner in an
            // independent scope, even if the factory already published.
            self.close_if_generation(my_gen);
            return Err(StartupError::Service(ServiceError::Closed));
        };

        if let Err(StartupError::Initialization(_)) = &outcome {
            // Join the failed owner BEFORE returning handle to `Idle` for retry
            // (`guide/src/stdlib/sync.md#error-types`, historical design archive: `book/plan.md` line 557).
            {
                let _mask = CancelMaskGuard::enter();
                let _ = scope.join(owner_handle);
            }
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.start_generation == my_gen
                && matches!(st.lifecycle, ServiceLifecycle::Starting { .. })
            {
                // Bump generation so the old scope's cancel hook becomes inert!
                st.start_generation = st.start_generation.wrapping_add(1).max(1);
                st.lifecycle = ServiceLifecycle::Idle;
            }
        }

        outcome
    }

    /// Submits `work` to the service owner and waits for its typed reply `R`
    /// (`handle.call { state in ... }`).
    ///
    /// - Before readiness -> `Err(ServiceCallError::Service(ServiceError::Unavailable))`
    /// - After shutdown -> `Err(ServiceCallError::Service(ServiceError::Closed))`
    /// - Synchronous self-call from owner task -> fails immediately with
    ///   `Unavailable` **before** waiting for mailbox capacity!
    /// - Shutdown before dispatch -> `Closed` (0 invocations).
    /// - Shutdown after dispatch before reply -> `OutcomeUnknown`.
    /// - A live caller keeps a reply published before shutdown.
    /// - Caller cancellation/timeout -> withdraws if queued (0 invocations), or
    ///   marks abandoned after dispatch (dropping any late reply once).
    pub fn call<R, F>(&self, work: F) -> Result<R, ServiceCallError>
    where
        R: Send + 'static,
        F: FnOnce(&mut State) -> R + Send + 'static,
    {
        let (entry_id, slot) = self.enqueue(work)?;
        self.wait_reply(entry_id, &slot, None::<fn()>)
    }

    /// Hold the admission lock through enqueue so a new request cannot
    /// take capacity just granted to an older waiter.
    fn reserve(&self) -> Result<MutexGuard<'_, ServiceInner<State>>, ServiceCallError> {
        let hooks = scheduler_hooks();
        let me = hooks.current_task_id();
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut first = false;
        loop {
            if let Some(intr) = hooks.check_interruption() {
                if first && let Some(next) = st.next_waiter() {
                    drop(st);
                    hooks.wake_waiter(&next);
                }
                return Err(ServiceCallError::Interrupted(intr));
            }
            match st.lifecycle {
                ServiceLifecycle::Running { owner_task_id } if owner_task_id != me => {}
                ServiceLifecycle::Closed => {
                    return Err(ServiceCallError::Service(ServiceError::Closed));
                }
                // Includes a synchronous self-call, even when the queue is full.
                _ => return Err(ServiceCallError::Service(ServiceError::Unavailable)),
            }
            if st.queue.len() < st.capacity && (first || st.capacity_waiters.is_empty()) {
                return Ok(st);
            }

            let waiter = hooks.create_waiter();
            st.capacity_waiters.push_back(waiter);
            drop(st);
            let _ = hooks.park_waiter(&waiter, true);
            hooks.retire_waiter(&waiter);
            st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            first = st.capacity_waiters.front() == Some(&waiter);
            if first {
                st.capacity_waiters.pop_front();
            } else if let Some(i) = st.capacity_waiters.iter().position(|w| *w == waiter) {
                st.capacity_waiters.remove(i);
            }
        }
    }

    /// Test variant of [`Self::call`]. Pause once between reply publication
    /// and consumption, even if the owner finished before the caller parked.
    pub fn call_with_hooks<R, H, F>(
        &self,
        on_before_read_reply: H,
        work: F,
    ) -> Result<R, ServiceCallError>
    where
        R: Send + 'static,
        H: FnOnce(),
        F: FnOnce(&mut State) -> R + Send + 'static,
    {
        let (entry_id, slot) = self.enqueue(work)?;
        self.wait_reply(entry_id, &slot, Some(on_before_read_reply))
    }

    fn enqueue<R, F>(&self, work: F) -> Result<(u64, Arc<ReplySlot<R>>), ServiceCallError>
    where
        R: Send + 'static,
        F: FnOnce(&mut State) -> R + Send + 'static,
    {
        let hooks = scheduler_hooks();
        let slot = ReplySlot::<R>::new();
        let entry_id = {
            let mut st = self.reserve()?;
            let entry_id = st.next_entry_id;
            st.next_entry_id = entry_id.wrapping_add(1);
            let slot_for_job = Arc::clone(&slot);
            let inner_for_job = Arc::clone(&self.inner);
            let job: OwnerJob<State> = Box::new(move |state| {
                let reply = work(state);
                let (wake, late_reply) = {
                    let mut inner = inner_for_job.lock().unwrap_or_else(|e| e.into_inner());
                    inner.in_flight = None;
                    slot_for_job.publish(reply)
                };
                drop(late_reply);
                wake
            });
            st.queue.push_back(MailboxEntry {
                entry_id,
                slot: slot.clone(),
                job,
            });
            let owner = st.owner_waiter.take();
            let next = st.next_waiter();
            drop(st);
            for waiter in [owner, next].into_iter().flatten() {
                hooks.wake_waiter(&waiter);
            }
            entry_id
        };

        Ok((entry_id, slot))
    }

    // Only the caller can consume a typed reply.
    fn wait_reply<R, H: FnOnce()>(
        &self,
        entry_id: u64,
        slot: &ReplySlot<R>,
        mut before_read_hook: Option<H>,
    ) -> Result<R, ServiceCallError> {
        let hooks = scheduler_hooks();
        loop {
            let waiter = {
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let mut slot_st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(intr) = hooks.check_interruption() {
                    // A reply can arrive after cancellation but before we
                    // resume. Leave it in the slot to drop outside both locks.
                    if !matches!(slot_st.outcome, ReplySlotOutcome::Pending) {
                        return Err(ServiceCallError::Interrupted(intr));
                    }
                    slot_st.outcome = ReplySlotOutcome::Abandoned;
                    let was_queued = slot_st.phase == SlotPhase::Queued;
                    drop(slot_st);
                    let mut withdrawn_entry = None;
                    let mut cap_wake = None;
                    if was_queued
                        && let Some(pos) = st.queue.iter().position(|e| e.entry_id == entry_id)
                    {
                        withdrawn_entry = st.queue.remove(pos);
                        cap_wake = st.next_waiter();
                    }
                    drop(st);
                    // Drop withdrawn closure outside lock (0 invocations!).
                    drop(withdrawn_entry);
                    if let Some(w) = cap_wake {
                        hooks.wake_waiter(&w);
                    }
                    return Err(ServiceCallError::Interrupted(intr));
                }
                match &mut slot_st.outcome {
                    ReplySlotOutcome::Replied(opt) => {
                        if let Some(callback) = before_read_hook.take() {
                            // The callback may wait for shutdown. Let the
                            // owner close, then recheck caller cancellation.
                            drop(slot_st);
                            drop(st);
                            callback();
                            continue;
                        }
                        if let Some(reply) = opt.take() {
                            return Ok(reply);
                        }
                        return Err(ServiceCallError::Service(ServiceError::OutcomeUnknown));
                    }
                    ReplySlotOutcome::Closed => {
                        return Err(ServiceCallError::Service(ServiceError::Closed));
                    }
                    ReplySlotOutcome::OutcomeUnknown => {
                        return Err(ServiceCallError::Service(ServiceError::OutcomeUnknown));
                    }
                    ReplySlotOutcome::Abandoned => {
                        return Err(ServiceCallError::Interrupted(Interruption::Cancelled));
                    }
                    ReplySlotOutcome::Pending => {
                        let w = hooks.create_waiter();
                        slot_st.waiter = Some(w);
                        w
                    }
                }
            };

            let _ = hooks.park_waiter(&waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&waiter);

            {
                let mut slot_st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                if slot_st.waiter == Some(waiter) {
                    slot_st.waiter = None;
                }
            }
        }
    }

    /// Permanently closes this service, waking all capacity and reply waiters
    /// with `.closed` (before dispatch) or `.outcomeUnknown` (after dispatch
    /// before reply publication), preserving any already-published reply, and
    /// cancelling the owner task.
    pub fn close(&self) {
        self.close_internal(None);
    }

    /// Closes this service only if its `start_generation` still matches
    /// `expected_gen` (preventing a stale scope cancel hook from a failed
    /// startup attempt from closing a retried `serve`).
    fn close_if_generation(&self, expected_gen: u64) {
        self.close_internal(Some(expected_gen));
    }

    fn close_internal(&self, expected_gen: Option<u64>) {
        let (wakes, retired_entries, owner_to_cancel) = {
            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(expected) = expected_gen
                && st.start_generation != expected
            {
                return;
            }
            let prev = st.lifecycle;
            st.lifecycle = ServiceLifecycle::Closed;

            let mut wakes = Vec::new();
            wakes.extend(st.capacity_waiters.drain(..));

            let mut retired_entries = Vec::new();
            while let Some(entry) = st.queue.pop_front() {
                if let Some(w) = entry.slot.close_before_dispatch() {
                    wakes.push(w);
                }
                retired_entries.push(entry);
            }

            if let Some(ref in_flight) = st.in_flight
                && let Some(w) = in_flight.close_after_dispatch()
            {
                wakes.push(w);
            }

            if let Some(owner_w) = st.owner_waiter.take() {
                wakes.push(owner_w);
            }

            let owner_to_cancel = match prev {
                ServiceLifecycle::Running { owner_task_id } => Some(owner_task_id),
                ServiceLifecycle::Starting { owner_task_id } => owner_task_id,
                ServiceLifecycle::Idle | ServiceLifecycle::Closed => None,
            };

            (wakes, retired_entries, owner_to_cancel)
        };

        // Wake waiters and drop retired queued closures outside the lock.
        let hooks = scheduler_hooks();
        for w in wakes {
            hooks.wake_waiter(&w);
        }
        drop(retired_entries);
        if let Some(owner_tid) = owner_to_cancel {
            hooks.notify_task_interrupted(owner_tid, Interruption::Cancelled);
        }
    }
}

// ---------------------------------------------------------------------------
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// Maps a [`ServiceError`] to its C ABI `*out_err_kind`: one more than the
/// tag of the case, because zero is [`finch_abi::status::SERVICE_FACTORY_ERROR`].
pub(crate) const fn service_error_kind_code(err: ServiceError) -> u8 {
    let case = match err {
        ServiceError::Unavailable => ServiceErrorCase::Unavailable,
        ServiceError::Closed => ServiceErrorCase::Closed,
        ServiceError::OutcomeUnknown => ServiceErrorCase::OutcomeUnknown,
    };
    case.tag() as u8 + 1
}

/// Writes `val` to `out` when `out` is non-null.
///
/// # Safety
/// If `out` is non-null, it must point to writable `u8` storage.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
pub(crate) unsafe fn write_opt_u8(out: *mut u8, val: u8) {
    if !out.is_null() {
        // SAFETY: Caller guarantees `out` is writable when non-null.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        unsafe { *out = val };
    }
}

/// The low-level word ABI and compiled Finch closures use separate state
/// representations. The owner task constructs and destroys both locally.
pub(crate) enum RawState {
    Scalar(RawPayload),
    Finch(ElemBox),
}

/// Client references share a handle. The owner task and its cancellation hook
/// hold their own mailbox references until scope shutdown.
pub type RtService = ObjHeader;

static SERVICE_DESC: HandleDesc<Service<RawState>> = HandleDesc::new(0x4649_4E43_485F_5356);

/// # Safety
/// The caller holds a live service claim for the duration of the borrow.
// SAFETY: A service handle owns its boxed mailbox reference until final release.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub(crate) unsafe fn service_ref<'a>(service: *const RtService) -> &'a Service<RawState> {
    // SAFETY: The caller keeps the service alive and the descriptor checks its type.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    match unsafe { handle_ref::<Service<RawState>>(service, &SERVICE_DESC) } {
        Some(service) => service,
        None => std::process::abort(),
    }
}

/// C ABI service factory signature:
/// `(ctx, out_state_word, out_err_word) -> CallStatus (0=Ok, 1=Err)`.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub type RtServiceFactoryFn =
    unsafe extern "C" fn(ctx: *mut u8, out_state: *mut usize, out_err: *mut usize) -> u8;

/// C ABI service call work signature:
/// `(state_word, ctx, out_reply_word) -> CallStatus (0=Ok)`.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub type RtServiceCallFn =
    unsafe extern "C" fn(state_word: usize, ctx: *mut u8, out_reply: *mut usize) -> u8;

/// Allocates a new idle `Service` handle with `capacity` (`0` uses
/// [`DEFAULT_MAILBOX_CAPACITY`]) (`finch_abi::symbols::RT_SERVICE_NEW`).
// KANI: proof_service_c_abi_null_and_lifecycle_guards
#[unsafe(no_mangle)]
pub extern "C" fn rt_service_new(capacity: usize) -> *mut RtService {
    let cap = if capacity == 0 {
        DEFAULT_MAILBOX_CAPACITY
    } else {
        capacity
    };
    new_handle(&SERVICE_DESC, Service::<RawState>::with_capacity(cap))
}

/// Return a new claim on the persistent service for one module declaration.
///
/// # Safety
/// The slot is a distinct, zero-initialized, pointer-aligned compiler
/// global. It remains allocated and exclusively managed here until exit.
// SAFETY: The compiler emits a single atomic pointer per declaration.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_module_service(
    slot: &AtomicPtr<RtService>,
    capacity: usize,
) -> *mut RtService {
    // SAFETY: The dedicated slot holds only fresh shared service handles.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    unsafe { module_handle(slot, || rt_service_new(capacity)) }
}

/// Starts a `Service` owner inside `scope` (`finch_abi::symbols::RT_SERVICE_SERVE`).
///
/// Writes status code into `*out_err_kind` when returning `CallStatus::Err`:
/// - `1` = `ServiceError::Unavailable`
/// - `2` = `ServiceError::Closed`
/// - `3` = `StartupError::Initialization(err_word)` (writes `err_word` to `*out_err_word`)
///
/// # Safety
/// - `service` must be a valid live `RtService` pointer.
/// - `scope` must be a valid live `RtScope` pointer.
/// - `factory` must follow [`RtServiceFactoryFn`].
/// - `out_err_kind` and `out_err_word`, if non-null, must be writable.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub unsafe extern "C" fn rt_service_serve(
    service: *mut RtService,
    scope: *mut RtScope,
    factory: RtServiceFactoryFn,
    ctx: *mut u8,
    drop_state: Option<unsafe extern "C" fn(usize)>,
    out_err_kind: *mut u8,
    out_err_word: *mut usize,
) -> u8 {
    if service.is_null() || scope.is_null() {
        // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        unsafe { write_opt_u8(out_err_kind, 1) };
        return CallStatus::Err.as_u8();
    }
    // SAFETY: Caller guarantees `service` and `scope` are live valid pointers.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let svc_ref = unsafe { service_ref(service) };
    // SAFETY: Caller guarantees `scope` is a live valid `RtScope`.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let scope_arc = unsafe { &(*scope).scope };

    // SAFETY: Finch handoff rules guarantee factory captures are `Send`.
    // KANI: proof_service_raw_state_and_owned_env_lifecycle
    let ctx_send = unsafe { Pack::from_optional(ctx, None) };

    let res = svc_ref.serve(scope_arc, move || {
        let mut state_word: usize = 0;
        let mut err_word: usize = 0;
        let raw_ctx = ctx_send.take();
        // SAFETY: Caller guarantees `factory` and `ctx` satisfy the C ABI, and
        // `drop_state` (when `Some`) releases `state_word` once on owner exit.
        // KANI: proof_service_c_abi_null_and_lifecycle_guards, proof_service_raw_state_and_owned_env_lifecycle
        let status = unsafe { factory(raw_ctx, &mut state_word, &mut err_word) };
        if status == CallStatus::Ok.as_u8() {
            // SAFETY: `state_word` was initialized by `factory` and paired with `drop_state`.
            // KANI: proof_service_raw_state_and_owned_env_lifecycle
            Ok(RawState::Scalar(unsafe {
                RawPayload::from_unsafe(state_word, drop_state)
            }))
        } else {
            Err(err_word)
        }
    });

    match res {
        Ok(()) => CallStatus::Ok.as_u8(),
        Err(StartupError::Service(ServiceError::Unavailable)) => {
            // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { write_opt_u8(out_err_kind, 1) };
            CallStatus::Err.as_u8()
        }
        Err(StartupError::Service(ServiceError::Closed | ServiceError::OutcomeUnknown)) => {
            // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { write_opt_u8(out_err_kind, 2) };
            CallStatus::Err.as_u8()
        }
        Err(StartupError::Initialization(err_word)) => {
            // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { write_opt_u8(out_err_kind, 3) };
            if !out_err_word.is_null() {
                // SAFETY: Caller guarantees `out_err_word` is writable.
                // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
                unsafe { *out_err_word = err_word };
            }
            CallStatus::Err.as_u8()
        }
    }
}

/// Submits a typed call to `service` (`finch_abi::symbols::RT_SERVICE_CALL`).
///
/// On `CallStatus::Ok` (0), writes the reply word to `*out_reply`.
/// On `CallStatus::Err` (1), writes the `ServiceError` tag to `*out_err_kind`:
/// - `1` = `Unavailable`
/// - `2` = `Closed`
/// - `3` = `OutcomeUnknown`
///
/// On `CallStatus::Cancel` (2), the calling task was interrupted.
///
/// # Safety
/// - `service` must be a valid live `RtService` pointer.
/// - `work` must follow [`RtServiceCallFn`].
/// - `out_reply` and `out_err_kind`, if non-null, must be writable.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub unsafe extern "C" fn rt_service_call(
    service: *mut RtService,
    work: RtServiceCallFn,
    ctx: *mut u8,
    drop_reply: Option<unsafe extern "C" fn(usize)>,
    out_reply: *mut usize,
    out_err_kind: *mut u8,
) -> u8 {
    if service.is_null() {
        // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        unsafe { write_opt_u8(out_err_kind, 1) };
        return CallStatus::Err.as_u8();
    }
    // SAFETY: Caller guarantees `service` is a valid live `RtService` pointer.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let svc_ref = unsafe { service_ref(service) };

    // SAFETY: Finch handoff rules guarantee call captures are `Send`.
    // KANI: proof_service_raw_state_and_owned_env_lifecycle
    let ctx_send = unsafe { Pack::from_optional(ctx, None) };

    let res = svc_ref.call(move |state: &mut RawState| {
        let RawState::Scalar(state) = state else {
            return None;
        };
        let mut reply_word: usize = 0;
        let raw_ctx = ctx_send.take();
        // SAFETY: Caller guarantees `work` and `ctx` satisfy the C ABI, and
        // `drop_reply` (when `Some`) releases an unclaimed `reply_word` once.
        // KANI: proof_service_c_abi_null_and_lifecycle_guards, proof_service_raw_state_and_owned_env_lifecycle
        let _ = unsafe { work(state.word, raw_ctx, &mut reply_word) };
        // SAFETY: `reply_word` is owned until delivered to caller or dropped.
        // KANI: proof_service_raw_state_and_owned_env_lifecycle
        Some(unsafe { RawPayload::from_unsafe(reply_word, drop_reply) })
    });

    match res {
        Ok(Some(reply)) => {
            if !out_reply.is_null() {
                let word = reply.into_word();
                // SAFETY: Caller guarantees `out_reply` is writable.
                // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
                unsafe { *out_reply = word };
            }
            CallStatus::Ok.as_u8()
        }
        Ok(None) => {
            // SAFETY: The optional error output is writable by contract.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe {
                write_opt_u8(
                    out_err_kind,
                    service_error_kind_code(ServiceError::Unavailable),
                )
            };
            CallStatus::Err.as_u8()
        }
        Err(ServiceCallError::Service(err)) => {
            let code = service_error_kind_code(err);
            // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { write_opt_u8(out_err_kind, code) };
            CallStatus::Err.as_u8()
        }
        Err(ServiceCallError::Interrupted(_)) => CallStatus::Cancel.as_u8(),
    }
}

/// Closes `service`. Compiled code does not call it.
///
/// # Safety
/// `service` must be a valid live `RtService` pointer.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub unsafe extern "C" fn rt_service_close(service: *mut RtService) {
    if service.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `service` is a valid live `RtService` pointer.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let svc_ref = unsafe { service_ref(service) };
    svc_ref.close();
}

/// Releases one client claim. The owner closes the mailbox on scope exit.
///
/// # Safety
/// `service` must be null or a live service with one claim transferred here.
// SAFETY: A live service is an acyclic ARC handle created by `rt_service_new`.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub unsafe fn rt_service_free(service: *mut RtService) {
    // SAFETY: The caller transfers one live claim or null.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    unsafe { rt_rc_dec_acyclic(service) };
}
