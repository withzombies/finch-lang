//! `Service<State>` actor mailbox with per-call typed reply slots, fallible
//! startup + retry, self-call rejection, and `.unavailable` / `.closed` /
//! `.outcomeUnknown` shutdown semantics (`guide/src/actors-locks-and-cleanup.md#module-level-state-rules`, `guide/src/stdlib/sync.md`,
//! historical design archive: `book/plan.md` lines 517–588).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use finch_abi::CallStatus;

use crate::scope::scope::{RtScope, Scope};
use crate::sync::bridge::{CancelMaskGuard, Interruption, TaskId, WaiterHandle, scheduler_hooks};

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

struct CapacityWaiter {
    id: u64,
    waiter: WaiterHandle,
}

struct ServiceInner<State> {
    capacity: usize,
    lifecycle: ServiceLifecycle,
    start_generation: u64,
    next_entry_id: u64,
    queue: VecDeque<MailboxEntry<State>>,
    capacity_waiters: VecDeque<CapacityWaiter>,
    in_flight: Option<Arc<dyn SlotControl>>,
    owner_waiter: Option<WaiterHandle>,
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
                queue: VecDeque::with_capacity(capacity),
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

        // One-shot startup readiness rendezvous between owner and `serve` caller.
        enum ReadyResult<E> {
            Pending,
            Ready,
            InitErr(E),
            Closed,
        }
        struct ReadySlot<E> {
            result: ReadyResult<E>,
            waiter: Option<WaiterHandle>,
        }
        let ready = Arc::new(Mutex::new(ReadySlot {
            result: ReadyResult::Pending,
            waiter: None,
        }));

        // Register a generation-scoped cancel hook so scope exit immediately
        // closes admission and marks any in-flight call `.outcomeUnknown` —
        // while a stale hook from a failed startup attempt can never close a
        // subsequent retried `serve` in another scope!
        let service_for_hook = self.clone();
        let ready_for_hook = Arc::clone(&ready);
        scope.register_on_cancel(Arc::new(move || {
            service_for_hook.close_if_generation(my_gen);
            let wake = {
                let mut r = ready_for_hook.lock().unwrap_or_else(|e| e.into_inner());
                if matches!(r.result, ReadyResult::Pending) {
                    r.result = ReadyResult::Closed;
                    r.waiter.take()
                } else {
                    None
                }
            };
            if let Some(w) = wake {
                scheduler_hooks().wake_waiter(&w);
            }
        }));

        let service_for_owner = self.clone();
        let ready_for_owner = Arc::clone(&ready);
        let owner_handle = scope.spawn(move |ctx| {
            let owner_tid = ctx.task_id();
            {
                let mut st = service_for_owner
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if matches!(st.lifecycle, ServiceLifecycle::Starting { .. }) {
                    st.lifecycle = ServiceLifecycle::Starting {
                        owner_task_id: Some(owner_tid),
                    };
                }
            }

            // Run factory on the owner task!
            let state_result = make_state();
            let mut state = match state_result {
                Ok(s) => s,
                Err(init_err) => {
                    let wake = {
                        let mut r = ready_for_owner.lock().unwrap_or_else(|e| e.into_inner());
                        r.result = ReadyResult::InitErr(init_err);
                        r.waiter.take()
                    };
                    if let Some(w) = wake {
                        scheduler_hooks().wake_waiter(&w);
                    }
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
                let wake = {
                    let mut r = ready_for_owner.lock().unwrap_or_else(|e| e.into_inner());
                    if matches!(r.result, ReadyResult::Pending) {
                        r.result = ReadyResult::Closed;
                    }
                    r.waiter.take()
                };
                if let Some(w) = wake {
                    scheduler_hooks().wake_waiter(&w);
                }
                return;
            }

            // Notify `serve` caller that the service is ready.
            {
                let wake = {
                    let mut r = ready_for_owner.lock().unwrap_or_else(|e| e.into_inner());
                    r.result = ReadyResult::Ready;
                    r.waiter.take()
                };
                if let Some(w) = wake {
                    scheduler_hooks().wake_waiter(&w);
                }
            }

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
                        let cap_wake = st.capacity_waiters.pop_front().map(|cw| cw.waiter);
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

        // Wait for readiness or failure from the owner task.
        let hooks = scheduler_hooks();
        let mut interrupted_during_startup = false;
        let outcome = loop {
            let waiter = {
                let mut r = ready.lock().unwrap_or_else(|e| e.into_inner());
                match std::mem::replace(&mut r.result, ReadyResult::Pending) {
                    ReadyResult::Ready => break Ok(()),
                    ReadyResult::InitErr(e) => break Err(StartupError::Initialization(e)),
                    ReadyResult::Closed => break Err(StartupError::Service(ServiceError::Closed)),
                    ReadyResult::Pending => {
                        if hooks.check_interruption().is_some() {
                            interrupted_during_startup = true;
                            break Err(StartupError::Service(ServiceError::Closed));
                        }
                        let w = hooks.create_waiter();
                        r.waiter = Some(w);
                        w
                    }
                }
            };
            let _ = hooks.park_waiter(&waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&waiter);
            let mut r = ready.lock().unwrap_or_else(|e| e.into_inner());
            if r.waiter == Some(waiter) {
                r.waiter = None;
            }
        };

        if interrupted_during_startup {
            // Close this startup generation and cancel the spawned owner so it
            // cannot transition `Starting -> Running` after `serve` returns
            // `Closed`.
            self.close_if_generation(my_gen);
        }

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
    /// - Reply published before shutdown -> preserved `Ok(reply)`.
    /// - Caller cancellation/timeout -> withdraws if queued (0 invocations), or
    ///   marks abandoned after dispatch (dropping any late reply once).
    pub fn call<R, F>(&self, work: F) -> Result<R, ServiceCallError>
    where
        R: Send + 'static,
        F: FnOnce(&mut State) -> R + Send + 'static,
    {
        self.call_with_hooks(|| {}, work)
    }

    /// Test-hooked variant of [`Self::call`] invoking `on_after_reply_ready`
    /// right before the caller checks its reply slot after parking (used to
    /// deterministically delay caller resumption after reply publication and
    /// race it against shutdown, historical design archive: `book/plan.md` line 584).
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
        let hooks = scheduler_hooks();
        let me = hooks.current_task_id();

        let slot = ReplySlot::<R>::new();
        let mut pending_work = Some(work);

        // Step 1: Reserve capacity & enqueue (cancellable on full mailbox).
        let entry_id = loop {
            let cap_wait = {
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                match st.lifecycle {
                    ServiceLifecycle::Idle | ServiceLifecycle::Starting { .. } => {
                        drop(st);
                        drop(pending_work);
                        return Err(ServiceCallError::Service(ServiceError::Unavailable));
                    }
                    ServiceLifecycle::Closed => {
                        drop(st);
                        drop(pending_work);
                        return Err(ServiceCallError::Service(ServiceError::Closed));
                    }
                    ServiceLifecycle::Running { owner_task_id } => {
                        // Self-call check BEFORE checking/waiting for capacity!
                        if owner_task_id == me {
                            drop(st);
                            drop(pending_work);
                            return Err(ServiceCallError::Service(ServiceError::Unavailable));
                        }
                    }
                }

                if let Some(intr) = hooks.check_interruption() {
                    drop(st);
                    drop(pending_work);
                    return Err(ServiceCallError::Interrupted(intr));
                }

                if st.queue.len() < st.capacity {
                    let entry_id = st.next_entry_id;
                    st.next_entry_id += 1;

                    let Some(work_fn) = pending_work.take() else {
                        drop(st);
                        return Err(ServiceCallError::Service(ServiceError::Unavailable));
                    };
                    let slot_for_job = Arc::clone(&slot);
                    let inner_for_job = Arc::clone(&self.inner);
                    let job: OwnerJob<State> = Box::new(move |state: &mut State| {
                        let reply = work_fn(state);
                        let (wake, late_reply) = {
                            let mut inner = inner_for_job.lock().unwrap_or_else(|e| e.into_inner());
                            inner.in_flight = None;
                            slot_for_job.publish(reply)
                        };
                        // Drop late unclaimed reply once outside all locks!
                        drop(late_reply);
                        wake
                    });

                    let slot_ctrl: Arc<dyn SlotControl> = slot.clone();
                    st.queue.push_back(MailboxEntry {
                        entry_id,
                        slot: slot_ctrl,
                        job,
                    });
                    let owner_wake = st.owner_waiter.take();
                    drop(st);
                    if let Some(w) = owner_wake {
                        hooks.wake_waiter(&w);
                    }
                    break entry_id;
                }

                // Mailbox full: park cancellably waiting for capacity.
                let cid = st.next_entry_id;
                st.next_entry_id += 1;
                let w = hooks.create_waiter();
                st.capacity_waiters
                    .push_back(CapacityWaiter { id: cid, waiter: w });
                (cid, w)
            };

            let (cid, waiter) = cap_wait;
            let _ = hooks.park_waiter(&waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&waiter);

            let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            st.capacity_waiters.retain(|cw| cw.id != cid);
            if matches!(st.lifecycle, ServiceLifecycle::Closed) {
                drop(st);
                drop(pending_work);
                return Err(ServiceCallError::Service(ServiceError::Closed));
            }
            if let Some(intr) = hooks.check_interruption() {
                drop(st);
                drop(pending_work);
                return Err(ServiceCallError::Interrupted(intr));
            }
        };

        // Step 2: Wait for reply on our per-call typed ReplySlot<R>.
        let mut before_read_hook = Some(on_before_read_reply);
        loop {
            let waiter = {
                let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                let mut slot_st = slot.state.lock().unwrap_or_else(|e| e.into_inner());
                match &mut slot_st.outcome {
                    ReplySlotOutcome::Replied(opt) => {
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
                        if let Some(intr) = hooks.check_interruption() {
                            slot_st.outcome = ReplySlotOutcome::Abandoned;
                            let was_queued = slot_st.phase == SlotPhase::Queued;
                            drop(slot_st);
                            let mut withdrawn_entry = None;
                            let mut cap_wake = None;
                            if was_queued
                                && let Some(pos) =
                                    st.queue.iter().position(|e| e.entry_id == entry_id)
                            {
                                withdrawn_entry = st.queue.remove(pos);
                                cap_wake = st.capacity_waiters.pop_front().map(|cw| cw.waiter);
                            }
                            drop(st);
                            // Drop withdrawn closure outside lock (0 invocations!).
                            drop(withdrawn_entry);
                            if let Some(w) = cap_wake {
                                hooks.wake_waiter(&w);
                            }
                            return Err(ServiceCallError::Interrupted(intr));
                        }
                        let w = hooks.create_waiter();
                        slot_st.waiter = Some(w);
                        w
                    }
                }
            };

            let _ = hooks.park_waiter(&waiter, /* respect_cancel = */ true);
            hooks.retire_waiter(&waiter);

            if let Some(cb) = before_read_hook.take() {
                cb();
            }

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
            while let Some(cw) = st.capacity_waiters.pop_front() {
                wakes.push(cw.waiter);
            }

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

/// Maps a [`ServiceError`] variant to its C ABI `*out_err_kind` tag (`1..=3`).
pub(crate) const fn service_error_kind_code(err: ServiceError) -> u8 {
    match err {
        ServiceError::Unavailable => 1,
        ServiceError::Closed => 2,
        ServiceError::OutcomeUnknown => 3,
    }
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

/// Copies up to `min(src.len(), max_len)` bytes from `src` into non-null `dst`.
///
/// # Safety
/// If `dst` is non-null and `min(src.len(), max_len) > 0`, `dst` must point to at least
/// `min(src.len(), max_len)` writable bytes non-overlapping with `src`.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
pub(crate) unsafe fn copy_bounded_out_bytes(src: &[u8], dst: *mut u8, max_len: usize) {
    if dst.is_null() || src.is_empty() || max_len == 0 {
        return;
    }
    let copy_len = src.len().min(max_len);
    // SAFETY: Caller guarantees `dst` is valid and non-overlapping for `copy_len` writable bytes.
    // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
    unsafe {
        std::ptr::copy_nonoverlapping(src.as_ptr(), dst, copy_len);
    }
}

/// Computes the `usize`-word count for a `ThreeExit` outcome buffer covering a 16-byte
/// `OutcomeHeader` plus at least `payload_bytes` payload bytes.
pub(crate) fn outcome_buffer_words(payload_bytes: usize) -> usize {
    let min_bytes = 16usize.saturating_add(payload_bytes.max(core::mem::size_of::<usize>()));
    min_bytes
        .div_ceil(core::mem::size_of::<usize>())
        .saturating_add(2)
}

/// Pure decoded representation of a `ThreeExit` service factory outcome buffer
/// (free of `Drop` hooks so Kani can symbolically verify buffer decoding directly).
pub(crate) enum DecodedFactoryOutcome {
    Scalar(usize),
    ArcPtr(*mut finch_abi::ObjHeader),
    ErrBytes(Vec<u8>),
}

/// Decodes the `Result<State, E>` discriminant and payload from a `ThreeExit` outcome buffer
/// into a pure [`DecodedFactoryOutcome`] without attaching ARC drop hooks.
///
/// # Safety
/// `buf` must have been allocated with `outcome_buffer_words(required_payload)` where
/// `required_payload >= payload_offset + max(size_of::<usize>(), err_buf_size)`.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
pub(crate) unsafe fn decode_service_factory_outcome_raw(
    buf: &[usize],
    payload_offset: usize,
    state_is_arc: bool,
    err_buf_size: usize,
) -> DecodedFactoryOutcome {
    let outcome_ptr = buf.as_ptr().cast::<u8>();
    // SAFETY: `buf` covers at least `16 + 8` bytes, so `outcome_ptr + 16` holds a valid `u32` tag.
    // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
    let tag = unsafe { *(outcome_ptr.add(16).cast::<u32>()) };
    if tag == 0 {
        if state_is_arc {
            // SAFETY: Caller sized `buf` to cover `16 + payload_offset + size_of::<*mut ObjHeader>()`.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            let state_ptr = unsafe {
                *(outcome_ptr
                    .add(16 + payload_offset)
                    .cast::<*mut finch_abi::ObjHeader>())
            };
            DecodedFactoryOutcome::ArcPtr(state_ptr)
        } else {
            // SAFETY: Caller sized `buf` to cover `16 + payload_offset + size_of::<usize>()`.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            let state_word = unsafe { *(outcome_ptr.add(16 + payload_offset).cast::<usize>()) };
            DecodedFactoryOutcome::Scalar(state_word)
        }
    } else {
        let mut err_bytes = vec![0u8; err_buf_size];
        if err_buf_size > 0 {
            // SAFETY: Caller sized `buf` to cover `16 + payload_offset + err_buf_size` bytes.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe {
                std::ptr::copy_nonoverlapping(
                    outcome_ptr.add(16 + payload_offset),
                    err_bytes.as_mut_ptr(),
                    err_buf_size,
                );
            }
        }
        DecodedFactoryOutcome::ErrBytes(err_bytes)
    }
}

/// Decodes the `Result<State, E>` discriminant and payload from a `ThreeExit` outcome buffer.
///
/// # Safety
/// `buf` must have been allocated with `outcome_buffer_words(required_payload)` where
/// `required_payload >= payload_offset + max(size_of::<usize>(), err_buf_size)`.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
pub(crate) unsafe fn decode_service_factory_outcome(
    buf: &[usize],
    payload_offset: usize,
    state_is_arc: bool,
    err_buf_size: usize,
) -> Result<RawState, Vec<u8>> {
    // SAFETY: Caller upholds the `decode_service_factory_outcome_raw` buffer-sizing preconditions.
    // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
    match unsafe {
        decode_service_factory_outcome_raw(buf, payload_offset, state_is_arc, err_buf_size)
    } {
        DecodedFactoryOutcome::Scalar(word) => Ok(RawState::Scalar {
            word,
            drop_fn: None,
        }),
        DecodedFactoryOutcome::ArcPtr(ptr) => Ok(RawState::ArcObj(ptr)),
        DecodedFactoryOutcome::ErrBytes(bytes) => Err(bytes),
    }
}

/// Pure ownership release predicate for `OwnedClosureEnv::drop`.
pub(crate) const fn should_drop_unconsumed_closure_env(consumed: bool, ptr: *mut u8) -> bool {
    !consumed && !ptr.is_null()
}

/// Converts a scalar state word into a provenance-free `*mut u8` for closure calls.
pub(crate) fn scalar_word_as_closure_ptr(word: usize) -> *mut u8 {
    core::ptr::without_provenance_mut(word)
}

pub(crate) enum RawState {
    Scalar {
        word: usize,
        drop_fn: Option<unsafe extern "C" fn(usize)>,
    },
    ArcObj(*mut finch_abi::ObjHeader),
}

// SAFETY: `RawState::ArcObj` points to a Finch object owned exclusively by the
// service's owner task (or promoted to shared atomic RC mode before handoff).
// KANI: proof_service_raw_state_and_owned_env_lifecycle
unsafe impl Send for RawState {}

impl RawState {
    pub(crate) fn as_scalar_word(&self) -> usize {
        match *self {
            Self::Scalar { word, .. } => word,
            Self::ArcObj(ptr) => ptr.addr(),
        }
    }

    pub(crate) fn as_closure_state_ptr(&self) -> *mut u8 {
        match *self {
            Self::Scalar { word, .. } => scalar_word_as_closure_ptr(word),
            Self::ArcObj(ptr) => ptr.cast::<u8>(),
        }
    }
}

impl Drop for RawState {
    fn drop(&mut self) {
        match self {
            Self::Scalar { word, drop_fn } => {
                if let Some(f) = drop_fn.take() {
                    // SAFETY: Caller supplied `drop_fn` to release owner state once on owner task.
                    // KANI: proof_service_raw_state_and_owned_env_lifecycle
                    unsafe { f(*word) };
                }
            }
            Self::ArcObj(ptr) => {
                let raw = core::mem::replace(ptr, core::ptr::null_mut());
                if !raw.is_null() {
                    // SAFETY: `raw` is an owned ARC object pointer created by the factory
                    // with intact pointer provenance; released once on service teardown.
                    // KANI: proof_service_raw_state_and_owned_env_lifecycle
                    unsafe { crate::arc::header::rt_rc_dec(raw) };
                }
            }
        }
    }
}

/// Opaque C ABI handle for a `Service`.
pub struct RtService {
    service: Service<RawState>,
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
    Box::into_raw(Box::new(RtService {
        service: Service::with_capacity(cap),
    }))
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
#[unsafe(no_mangle)]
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
    let svc_ref = unsafe { &(*service).service };
    // SAFETY: Caller guarantees `scope` is a live valid `RtScope`.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let scope_arc = unsafe { &(*scope).scope };

    struct SendPtr(*mut u8);
    // SAFETY: Finch handoff rules guarantee factory captures are `Send`.
    // KANI: proof_service_raw_state_and_owned_env_lifecycle
    unsafe impl Send for SendPtr {}
    let ctx_send = SendPtr(ctx);

    let res = svc_ref.serve(scope_arc, move || {
        let mut state_word: usize = 0;
        let mut err_word: usize = 0;
        let raw_ctx = ctx_send;
        // SAFETY: Caller guarantees `factory` and `ctx` satisfy the C ABI.
        // KANI: proof_service_c_abi_null_and_lifecycle_guards
        let status = unsafe { factory(raw_ctx.0, &mut state_word, &mut err_word) };
        if status == CallStatus::Ok.as_u8() {
            Ok(RawState::Scalar {
                word: state_word,
                drop_fn: drop_state,
            })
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
#[unsafe(no_mangle)]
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
    let svc_ref = unsafe { &(*service).service };

    struct SendPtr(*mut u8);
    // SAFETY: Finch handoff rules guarantee call captures are `Send`.
    // KANI: proof_service_raw_state_and_owned_env_lifecycle
    unsafe impl Send for SendPtr {}
    let ctx_send = SendPtr(ctx);

    struct RawReply {
        word: usize,
        drop_fn: Option<unsafe extern "C" fn(usize)>,
    }
    impl Drop for RawReply {
        fn drop(&mut self) {
            if let Some(f) = self.drop_fn.take() {
                // SAFETY: Drops unclaimed/late reply exactly once.
                // KANI: proof_service_raw_state_and_owned_env_lifecycle
                unsafe { f(self.word) };
            }
        }
    }

    let res = svc_ref.call(move |state: &mut RawState| {
        let mut reply_word: usize = 0;
        let raw_ctx = ctx_send;
        // SAFETY: Caller guarantees `work` and `ctx` satisfy the C ABI.
        // KANI: proof_service_c_abi_null_and_lifecycle_guards
        let _ = unsafe { work(state.as_scalar_word(), raw_ctx.0, &mut reply_word) };
        RawReply {
            word: reply_word,
            drop_fn: drop_reply,
        }
    });

    match res {
        Ok(mut reply) => {
            let word = reply.word;
            reply.drop_fn = None;
            if !out_reply.is_null() {
                // SAFETY: Caller guarantees `out_reply` is writable.
                // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
                unsafe { *out_reply = word };
            }
            CallStatus::Ok.as_u8()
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

/// Closes `service` (`finch_abi::symbols::RT_SERVICE_CLOSE`).
///
/// # Safety
/// `service` must be a valid live `RtService` pointer.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_service_close(service: *mut RtService) {
    if service.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `service` is a valid live `RtService` pointer.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let svc_ref = unsafe { &(*service).service };
    svc_ref.close();
}

/// Frees a C ABI `RtService` allocated by `rt_service_new`.
///
/// # Safety
/// `service` must be null or a valid pointer from `rt_service_new` not yet freed.
// KANI: proof_service_c_abi_null_and_lifecycle_guards
pub unsafe fn rt_service_free(service: *mut RtService) {
    if !service.is_null() {
        // SAFETY: Caller transfers ownership from `rt_service_new`.
        // KANI: proof_service_c_abi_null_and_lifecycle_guards
        unsafe { drop(Box::from_raw(service)) };
    }
}

/// Owned `Send` wrapper for a transferred closure environment ARC handle.
///
/// If the closure is rejected, cancelled, or dropped before being invoked,
/// [`Drop`] releases the caller's transferred strong reference exactly once.
pub(crate) struct OwnedClosureEnv {
    pub(crate) ptr: *mut u8,
    pub(crate) consumed: bool,
}

// SAFETY: Finch handoff rules promote `env_ptr` to shared atomic RC mode
// (`rt_make_shared`) and verify all captures are `Send` prior to transfer.
// KANI: proof_service_raw_state_and_owned_env_lifecycle
unsafe impl Send for OwnedClosureEnv {}

impl OwnedClosureEnv {
    /// Marks the transferred environment claim as consumed by the compiled
    /// closure entrypoint and returns the raw environment pointer.
    pub(crate) fn take_ptr(&mut self) -> *mut u8 {
        self.consumed = true;
        self.ptr
    }
}

impl Drop for OwnedClosureEnv {
    fn drop(&mut self) {
        if should_drop_unconsumed_closure_env(self.consumed, self.ptr) {
            // SAFETY: Caller transferred one live strong reference to `ptr` and
            // `fn_ptr` never ran to consume it.
            // KANI: proof_service_raw_state_and_owned_env_lifecycle
            unsafe { crate::arc::header::rt_rc_dec(self.ptr.cast()) };
        }
    }
}

/// Starts a `Service` owner inside `scope` using a compiled `ThreeExit` Finch factory
/// closure `(outcome_ptr, env_ptr) -> u8` returning `Result<State, E>`.
///
/// Owns all cross-task data in heap-allocated/move closures (never passing caller-stack
/// pointers across tasks) and releases `env_ptr` if startup is rejected before the
/// factory closure runs.
///
/// # Safety
/// - `service` and `scope` must be valid live handles (or null, which returns `Unavailable`).
/// - `fn_ptr` must be a valid `ThreeExit` closure returning `Result<State, E>`.
/// - Caller transfers one strong reference to `env_ptr` (or passes null).
/// - `out_err_kind` and `out_err_buf` (when `err_buf_size > 0`) must be writable on caller's stack.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_service_serve_closure(
    service: *mut RtService,
    scope: *mut RtScope,
    fn_ptr: unsafe extern "C" fn(*mut u8, *mut u8) -> u8,
    env_ptr: *mut u8,
    result_size: usize,
    payload_offset: usize,
    state_is_arc: u8,
    out_err_kind: *mut u8,
    out_err_buf: *mut u8,
    err_buf_size: usize,
) -> u8 {
    let mut owned_env = OwnedClosureEnv {
        ptr: env_ptr,
        consumed: false,
    };

    if service.is_null() || scope.is_null() {
        // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        unsafe { write_opt_u8(out_err_kind, 1) };
        return CallStatus::Err.as_u8();
    }

    // SAFETY: Caller guarantees `service` and `scope` are live valid pointers.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let svc_ref = unsafe { &(*service).service };
    // SAFETY: Caller guarantees `scope` is a live valid `RtScope`.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let scope_arc = unsafe { &(*scope).scope };

    let res = svc_ref.serve(scope_arc, move || -> Result<RawState, Vec<u8>> {
        let required_payload = result_size
            .max(payload_offset.saturating_add(err_buf_size.max(core::mem::size_of::<usize>())));
        let words = outcome_buffer_words(required_payload);
        let mut buf = vec![0usize; words];
        let outcome_ptr = buf.as_mut_ptr().cast::<u8>();
        let env_raw = owned_env.take_ptr();
        // SAFETY: `fn_ptr` writes `Result<State, E>` into `outcome_ptr + 16` and consumes `env_ptr`.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        let _status = unsafe { fn_ptr(outcome_ptr, env_raw) };
        // SAFETY: `buf` was sized by `outcome_buffer_words(required_payload)` covering tag & payload.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        unsafe {
            decode_service_factory_outcome(&buf, payload_offset, state_is_arc != 0, err_buf_size)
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
        Err(StartupError::Initialization(err_bytes)) => {
            // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { write_opt_u8(out_err_kind, 3) };
            // SAFETY: Caller's `out_err_buf` covers `err_buf_size` writable bytes when non-null.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe { copy_bounded_out_bytes(&err_bytes, out_err_buf, err_buf_size) };
            CallStatus::Err.as_u8()
        }
    }
}

/// Submits a typed call to `service` using a compiled `ThreeExit` Finch closure
/// `(outcome_ptr, env_ptr, state_word) -> u8` returning `Reply` of `reply_size` bytes.
///
/// Owns all cross-task data in a move closure returning an owned `Vec<u8>` reply buffer,
/// copying into `reply_buf` only back on the caller's thread after `svc_ref.call` returns
/// `Ok`. If the caller is cancelled or the service closes mid-flight, no caller-stack
/// pointer is ever dereferenced by the owner task, and uninvoked `env_ptr` claims are
/// released via `Drop`.
///
/// # Safety
/// - `service` must be a valid live `RtService` pointer (or null, which returns `Unavailable`).
/// - `fn_ptr` must be a valid `ThreeExit` closure `(outcome_ptr, env_ptr, state) -> u8`.
/// - Caller transfers one strong reference to `env_ptr` (or passes null).
/// - `reply_buf` (when `reply_size > 0`) and `out_err_kind` must be writable on caller's stack.
// KANI: proof_service_outcome_buffer_and_out_ptr_bounds
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_service_call_closure(
    service: *mut RtService,
    fn_ptr: unsafe extern "C" fn(*mut u8, *mut u8, *mut u8) -> u8,
    env_ptr: *mut u8,
    state_is_arc: u8,
    reply_buf: *mut u8,
    reply_size: usize,
    out_err_kind: *mut u8,
) -> u8 {
    let mut owned_env = OwnedClosureEnv {
        ptr: env_ptr,
        consumed: false,
    };

    if service.is_null() {
        // SAFETY: Caller guarantees `out_err_kind` is writable when non-null.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        unsafe { write_opt_u8(out_err_kind, 1) };
        return CallStatus::Err.as_u8();
    }

    // SAFETY: Caller guarantees `service` is a valid live `RtService` pointer.
    // KANI: proof_service_c_abi_null_and_lifecycle_guards
    let svc_ref = unsafe { &(*service).service };

    let res = svc_ref.call(move |state: &mut RawState| -> (u8, Vec<u8>) {
        if (state_is_arc & 1) != 0
            && let RawState::ArcObj(state_ptr) = *state
            && !state_ptr.is_null()
        {
            // Retain `state` for the closure's consumed parameter claim so the service
            // preserves ownership of `state` across calls (with full pointer provenance).
            // SAFETY: `state_ptr` is a live ARC object header pointer owned by the service.
            // KANI: proof_service_raw_state_and_owned_env_lifecycle
            unsafe { crate::arc::header::rt_rc_inc(state_ptr) };
        }
        let words = outcome_buffer_words(reply_size);
        let mut buf = vec![0usize; words];
        let outcome_ptr = buf.as_mut_ptr().cast::<u8>();
        let env_raw = owned_env.take_ptr();
        let state_arg = state.as_closure_state_ptr();
        // SAFETY: `fn_ptr` writes `reply_size` bytes into `outcome_ptr + 16` and consumes `env_ptr`.
        // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
        let status = unsafe { fn_ptr(outcome_ptr, env_raw, state_arg) };
        let mut reply_bytes = Vec::new();
        if status == CallStatus::Ok.as_u8() && reply_size > 0 {
            if (state_is_arc & 2) != 0
                && reply_size == core::mem::size_of::<*mut finch_abi::ObjHeader>()
            {
                // Promote the returned ARC handle (and its reachable subtree) to `Shared`
                // atomic mode on the service actor thread BEFORE crossing the reply channel
                // to the caller thread, preventing non-atomic `Local` refcount races.
                // SAFETY: `outcome_ptr + 16` holds a live owned ARC handle returned by `fn_ptr`.
                // KANI: proof_service_raw_state_and_owned_env_lifecycle
                unsafe {
                    let reply_ptr = core::ptr::read_unaligned(
                        outcome_ptr.add(16).cast::<*mut finch_abi::ObjHeader>(),
                    );
                    if !reply_ptr.is_null() {
                        crate::arc::header::rt_make_shared(reply_ptr);
                    }
                }
            }
            reply_bytes.resize(reply_size, 0);
            // SAFETY: `outcome_ptr + 16` covers `reply_size` bytes inside `buf`.
            // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
            unsafe {
                std::ptr::copy_nonoverlapping(
                    outcome_ptr.add(16),
                    reply_bytes.as_mut_ptr(),
                    reply_size,
                );
            }
        }
        (status, reply_bytes)
    });

    match res {
        Ok((status, reply_bytes)) => {
            if status == CallStatus::Ok.as_u8() {
                // SAFETY: Caller's `reply_buf` is live and covers `reply_size` bytes when non-null.
                // KANI: proof_service_outcome_buffer_and_out_ptr_bounds
                unsafe { copy_bounded_out_bytes(&reply_bytes, reply_buf, reply_size) };
            }
            status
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
