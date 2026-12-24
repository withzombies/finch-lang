//! Structured concurrency `Scope` tree, `par let` child tracking, immediate
//! `par let ...?` failure signalling, competing-failure arbitration, and
//! masked `drain`.
//!
//! Implements the runtime semantics specified in `guide/src/stdlib/tasks.md`,
//! `guide/src/green-threads.md#structured-parallelism-with-par-let`, and historical design archive: `book/plan.md`.

mod tree;

use super::admission::{Launch as Launching, admit};
use super::claim::{Compiled, Place, Runner, take_child};
use std::any::Any;
use std::cell::Cell;
use std::sync::{Arc, Mutex, Weak};

use finch_abi::CallStatus;
use finch_abi::tbb::SiblingAdmission;

use crate::sched::park::WaitPolicy;
use crate::sync::actor::waits;
use crate::sync::bridge::{
    CancelMaskGuard, Interruption, ScopeId, Seat, TaskId, WaitResult, WaiterHandle,
    scheduler_hooks, try_callback,
};
use crate::sync::ids::{Block, Ids};

thread_local! {
    static SCOPE_IDS: Block = const { Cell::new((0, 0)) };
}
static NEXT_SCOPE_ID: Ids = Ids::new(&SCOPE_IDS);

/// Owned raw C ABI payload word with an optional single-run destructor.
///
/// Shared kernel across `Scope` outcomes, `RtChannel` items, and `RtService`
/// scalar states/replies.
pub struct RawPayload {
    pub word: usize,
    drop_fn: Option<unsafe extern "C" fn(usize)>,
}

impl RawPayload {
    /// Wraps a raw C ABI word with an optional safe destructor.
    #[inline]
    pub const fn from_safe(word: usize, drop_fn: Option<extern "C" fn(usize)>) -> Self {
        let drop_fn = match drop_fn {
            Some(f) => Some(f as unsafe extern "C" fn(usize)),
            None => None,
        };
        Self { word, drop_fn }
    }

    /// Wraps a raw C ABI word with an optional `unsafe extern "C"` destructor.
    ///
    /// # Safety
    /// When `drop_fn` is `Some(f)`, `f(word)` must be valid to invoke once if
    /// this `RawPayload` is dropped without [`Self::into_word`].
    // SAFETY: Callers pair an owned C-ABI word with its single-use destructor.
    // KANI: proof_channel_raw_item_single_drop_and_c_abi_lifecycle, proof_service_raw_state_and_owned_env_lifecycle
    #[inline]
    pub(crate) const unsafe fn from_unsafe(
        word: usize,
        drop_fn: Option<unsafe extern "C" fn(usize)>,
    ) -> Self {
        Self { word, drop_fn }
    }

    /// Transfers ownership of `word` to the caller, disarming any destructor.
    #[inline]
    pub fn into_word(mut self) -> usize {
        self.drop_fn = None;
        self.word
    }
}

impl Drop for RawPayload {
    fn drop(&mut self) {
        if let Some(f) = self.drop_fn.take() {
            // SAFETY: `from_safe` stores safe functions and `from_unsafe`
            // requires `f(self.word)` to be valid for one teardown on drop.
            // KANI: proof_par_result_ownership, proof_channel_raw_item_single_drop_and_c_abi_lifecycle, proof_service_raw_state_and_owned_env_lifecycle
            unsafe { f(self.word) };
        }
    }
}

/// Opaque payload carried across a child outcome or scope error slot.
///
/// Supports both typed Rust values (`Box<dyn Any + Send>`) and raw C ABI words
/// (`usize` with optional C destructor).
pub enum Payload {
    Empty,
    Typed(Box<dyn Any + Send>),
    Raw(RawPayload),
}

impl std::fmt::Debug for Payload {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(f, "Payload::Empty"),
            Self::Typed(_) => write!(f, "Payload::Typed(..)"),
            Self::Raw(r) => write!(f, "Payload::Raw({:#x})", r.word),
        }
    }
}

impl Payload {
    /// Wraps a typed Rust value.
    pub fn typed<T: Send + 'static>(val: T) -> Self {
        Self::Typed(Box::new(val))
    }

    /// Wraps a raw C ABI word with optional destructor.
    pub fn raw(word: usize, drop_fn: Option<extern "C" fn(usize)>) -> Self {
        Self::Raw(RawPayload::from_safe(word, drop_fn))
    }

    /// Downcasts and extracts a typed Rust value.
    pub fn into_typed<T: Send + 'static>(self) -> Result<T, Self> {
        match self {
            Self::Typed(boxed) => match boxed.downcast::<T>() {
                Ok(v) => Ok(*v),
                Err(b) => Err(Self::Typed(b)),
            },
            other => Err(other),
        }
    }

    /// Extracts the raw C ABI word without running any destructor.
    pub fn into_raw_word(self) -> usize {
        match self {
            Self::Raw(mut r) => {
                r.drop_fn = None;
                r.word
            }
            Self::Empty => 0,
            Self::Typed(_) => 0,
        }
    }
}

/// Terminal or in-progress outcome of a registered child task (`guide/src/stdlib/tasks.md`).
#[derive(Debug)]
pub enum ChildOutcome {
    Pending,
    Value(Payload),
    PropagatedErr(Payload),
    Cancelled,
}

/// Result of joining a child task from the parent.
#[derive(Debug)]
pub enum JoinOutcome {
    /// Child finished and produced a value payload.
    Value(Payload),
    /// Child finished with a propagated error payload.
    PropagatedErr(Payload),
    /// Child finished as cancelled.
    Cancelled,
    /// Join was interrupted before the child finished (e.g., ancestor cancel or
    /// targeted scope interruption from a failing sibling).
    Interrupted(Interruption),
}

/// Diagnostic record for secondary failures that arrived after `first_error`
/// was already claimed (`guide/src/green-threads.md#failure-propagation-and-immediate-sibling-cancellation`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecondaryErrorInfo {
    Parent,
    Child(u64),
}

/// Final outcome resolved when a [`Scope`] completes its masked drain.
#[derive(Debug)]
pub enum ScopeExitOutcome {
    /// All children drained cleanly with no winning error or outer cancel.
    Normal,
    /// The winning propagated error (from parent or first `par let ...?` child).
    Error(Payload),
    /// Ancestor cancellation or an enclosing scope's targeted interruption
    /// overrode any local result or local error.
    Interrupted(Interruption),
}

enum FirstErrorSlot {
    Parent {
        payload: Option<Payload>,
    },
    Child {
        child_id: u64,
        // Cancellation reaches a nested scope when its interrupted owner
        // resumes. Keep the winning child's wake live through that drain.
        cancellation: Option<waits::Canceller>,
        /// Populated only when the winning child finishes cleanup and publishes
        /// its terminal outcome (historical design archive: `book/plan.md` line 494).
        payload: Option<Payload>,
    },
}

/// Only Open accepts new children. Normal drain closes admission but leaves
/// admitted work runnable. Failure also closes it and marks the affected
/// children individually. Explicit cancellation applies to the whole scope
/// and remains in force through any later drain or failure.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    Open,
    Draining,
    Cancelled,
}

impl Admission {
    pub(crate) fn is_open(self) -> bool {
        self == Self::Open
    }

    pub(crate) fn close(&mut self) {
        if self.is_open() {
            *self = Self::Draining;
        }
    }

    pub(crate) fn cancel(&mut self) -> bool {
        std::mem::replace(self, Self::Cancelled) != Self::Cancelled
    }
}

pub(crate) struct ChildSlot {
    pub(crate) task_id: Option<TaskId>,
    propagates_err: bool,
    pub(crate) runner: Runner,
    cancelled: bool,
    signalled_err: bool,
    pub(crate) finished: bool,
    outcome_taken: bool,
    outcome: ChildOutcome,
    join_waiters: Vec<WaiterHandle>,
}

impl ChildSlot {
    pub(crate) fn new(propagates_err: bool) -> Self {
        Self {
            task_id: None,
            propagates_err,
            runner: Runner::Queue,
            cancelled: false,
            signalled_err: false,
            finished: false,
            outcome_taken: false,
            outcome: ChildOutcome::Pending,
            join_waiters: Vec::new(),
        }
    }

    // The worker can reach entry before the parent receives the task ID.
    pub(crate) fn enter(&mut self, admission: Admission, task: TaskId) -> bool {
        if self.runner == Runner::Owner {
            return false;
        }
        if self.task_id.is_none() {
            self.task_id = Some(task);
        }
        self.take_by(admission, Runner::Worker)
    }

    // An interruption of a child on the owner's task belongs to this scope.
    // Forget the queued task, which would only see a sticky cancellation.
    pub(crate) fn claim(&mut self, admission: Admission) -> bool {
        let taken = self.take_by(admission, Runner::Owner);
        if taken {
            self.task_id = None;
        }
        taken
    }

    fn take_by(&mut self, admission: Admission, by: Runner) -> bool {
        let cancelled = self.cancelled || admission == Admission::Cancelled;
        let next = take_child(self.runner, cancelled, by);
        self.runner = next.unwrap_or(self.runner);
        next.is_some()
    }

    fn runs_on_owner(&self) -> bool {
        self.runner == Runner::Owner && !self.finished
    }

    // Cancellation may have missed the child while its task ID was unknown.
    // Notify after unlocking, unless the child already finished.
    pub(crate) fn publish_task(&mut self, admission: Admission, task: TaskId) -> bool {
        self.task_id = Some(task);
        (self.cancelled || admission == Admission::Cancelled) && !self.finished
    }

    pub(crate) fn cancel(&mut self) -> Option<TaskId> {
        if self.finished {
            return None;
        }
        self.cancelled = true;
        self.task_id
    }
}

/// Owned by the queue until a worker or the owner takes the child.
struct Launch {
    /// Generated work. Rust work stays in the queued task.
    compiled: Option<Compiled>,
    /// Where generated code may also run on the owner's stack.
    place: Option<Place>,
    source: Option<waits::Canceller>,
}

/// The scheduler's entry for a child.
type Start = Box<dyn FnOnce(TaskId) + Send + 'static>;

struct Child {
    slot: ChildSlot,
    launch: Option<Launch>,
    /// Somebody holds the ID, for example to join the child.
    named: bool,
    /// `queue` still has to record the task. It may come after the child's end.
    unrecorded: bool,
}

impl Child {
    /// Nobody will ask for this child again, so another can have its slot.
    fn is_over(&self) -> bool {
        self.slot.finished && !self.named && !self.unrecorded
    }
}

// Both operations can run user code. Catch the call before releasing the
// final reference so a second panic in a capture's destructor cannot abort
// the cancellation walk. Synchronous hooks retain the calling task's mask.
fn run_cancel_hook(hook: Arc<dyn Fn() + Send + Sync>) {
    let _ = try_callback(|| hook());
    let _ = try_callback(|| drop(hook));
}

struct ScopeInner {
    owner_active: bool,
    admission: Admission,
    live_count: usize,
    /// The first child that a draining owner has not considered yet.
    next_claim: usize,
    /// The compiler proved that the owner drains right after the next spawn.
    hold_next: bool,
    /// That child, registered but not queued. The drain runs or queues it.
    held: Option<(u64, Start)>,
    children: Vec<Child>,
    /// IDs of children that are over. An accept loop starts any number of
    /// children in one scope, and only the live ones may cost memory.
    vacant: Vec<u64>,
    first_error: Option<FirstErrorSlot>,
    secondary_errors: Vec<SecondaryErrorInfo>,
    drain_waiters: Vec<WaiterHandle>,
    child_scopes: Vec<Weak<Scope>>,
    cancel_hooks: Vec<Arc<dyn Fn() + Send + Sync>>,
}

impl ScopeInner {
    // A slot never moves. A named child keeps its own, including after join
    // and cancellation. Child IDs are one-based. Zero identifies the parent at the ABI.
    fn child_index(id: u64) -> Option<usize> {
        usize::try_from(id.checked_sub(1)?).ok()
    }

    fn child(&self, id: u64) -> Option<&ChildSlot> {
        Some(&self.children.get(Self::child_index(id)?)?.slot)
    }

    fn child_mut(&mut self, id: u64) -> Option<&mut ChildSlot> {
        Some(&mut self.launched(id)?.slot)
    }

    fn launched(&mut self, id: u64) -> Option<&mut Child> {
        self.children.get_mut(Self::child_index(id)?)
    }

    fn add(&mut self, child: Child) -> u64 {
        if let Some(id) = self.vacant.pop()
            && let Some(slot) = self.launched(id)
        {
            *slot = child;
            return id;
        }
        self.children.push(child);
        self.children.len() as u64
    }

    /// Let a later child have this slot if nobody refers to it any more.
    ///
    /// One reference is easy to miss: the queued entry of a child that its owner
    /// claimed. It comes after the child's end and finds the slot by ID, so it must
    /// not meet a new child there. It cannot. The owner claims an unnamed child only
    /// at the drain, which has closed admission, and then no slot is given out
    /// again. A child that a worker started has used up its entry.
    fn vacate_if_over(&mut self, id: u64) {
        if self.launched(id).is_some_and(|child| child.is_over()) {
            self.vacant.push(id);
        }
    }
}

/// Handle referencing a child registered in a [`Scope`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ChildHandle {
    pub scope_id: ScopeId,
    pub child_id: u64,
}

/// Context passed into a spawned child task so it can inspect cancellation,
/// spawn nested scopes, or signal a `par let ...?` failure prior to cleanup.
pub struct ChildContext {
    scope: Arc<Scope>,
    child_id: u64,
    task_id: TaskId,
}

impl ChildContext {
    /// Returns the `TaskId` of this child task.
    pub fn task_id(&self) -> TaskId {
        self.task_id
    }

    /// Returns the child's identifier within its enclosing scope.
    pub fn child_id(&self) -> u64 {
        self.child_id
    }

    /// Returns a reference to the enclosing scope.
    pub fn scope(&self) -> &Arc<Scope> {
        &self.scope
    }

    /// Signals a `par let ...?` failure immediately, cancelling unfinished
    /// siblings and interrupting the parent **before** this child runs its
    /// cleanup (`guide/src/stdlib/tasks.md`, `guide/src/green-threads.md#structured-parallelism-with-par-let`, historical design archive: `book/plan.md` line 494).
    ///
    /// The actual error payload is NOT published to the parent until the child
    /// finishes cleanup and returns from its entry closure.
    pub fn signal_err(&self) {
        self.scope.signal_child_err_only(self.child_id);
    }

    /// Checks whether this child task has been requested to cancel.
    pub fn is_cancelled(&self) -> bool {
        scheduler_hooks().check_interruption().is_some()
            || self.scope.is_child_cancelled(self.child_id)
    }
}

/// Structured concurrency scope governing child task admission, failure
/// arbitration, cancellation propagation, and mandatory masked drain.
pub struct Scope {
    id: ScopeId,
    owner_task_id: TaskId,
    parent: Option<Arc<Scope>>,
    inner: Mutex<ScopeInner>,
}

/// An ID above that of every scope which this task has begun, and below that
/// of every scope which it begins later.
pub(crate) fn mark() -> ScopeId {
    ScopeId(NEXT_SCOPE_ID.next())
}

impl Scope {
    /// Begins a new structured scope owned by the currently executing task.
    ///
    /// If `parent` is already cancelled, the new scope starts cancelled with
    /// admission closed.
    pub fn begin(parent: Option<Arc<Scope>>) -> Arc<Self> {
        let id = mark();
        let owner_task_id = scheduler_hooks().current_task_id();

        let scope = Arc::new(Self {
            id,
            owner_task_id,
            parent,
            inner: Mutex::new(ScopeInner {
                owner_active: true,
                admission: Admission::Open,
                live_count: 0,
                next_claim: 0,
                hold_next: false,
                held: None,
                children: Vec::new(),
                vacant: Vec::new(),
                first_error: None,
                secondary_errors: Vec::new(),
                drain_waiters: Vec::new(),
                child_scopes: Vec::new(),
                cancel_hooks: Vec::new(),
            }),
        });

        // Publish the weak link or inherit cancellation under one lock.
        // Until then only this constructor can observe the new scope.
        if let Some(p) = &scope.parent {
            let mut p_inner = p.inner.lock().unwrap_or_else(|e| e.into_inner());
            if p_inner.admission == Admission::Cancelled {
                drop(p_inner);
                scope.cancel();
            } else {
                p_inner.child_scopes.retain(|w| w.strong_count() > 0);
                p_inner.child_scopes.push(Arc::downgrade(&scope));
            }
        }

        scope
    }

    /// Returns this scope's unique [`ScopeId`].
    pub fn id(&self) -> ScopeId {
        self.id
    }

    /// Returns the `TaskId` of the task that entered this scope.
    pub fn owner_task_id(&self) -> TaskId {
        self.owner_task_id
    }

    /// Returns the enclosing parent scope, if any.
    pub fn parent(&self) -> Option<&Arc<Scope>> {
        self.parent.as_ref()
    }

    /// Returns `true` if cancellation has been requested on this scope.
    pub fn is_cancelled(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.admission == Admission::Cancelled
    }

    /// Returns `true` if admission is still open.
    pub fn is_admission_open(&self) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.admission.is_open()
    }

    /// Returns the current number of live (unfinished) children in this scope.
    pub fn live_count(&self) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.live_count
    }

    /// Returns a snapshot of secondary failures recorded after `first_error`.
    pub fn secondary_errors(&self) -> Vec<SecondaryErrorInfo> {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.secondary_errors.clone()
    }

    /// Registers a non-parking callback for cancellation or drain. If
    /// admission is already closed, the callback runs immediately. It always
    /// runs outside the scope lock. An unwinding Rust panic is reported to
    /// the panic hook and does not propagate to the caller or skip later
    /// callbacks, child cancellation or waiter notifications.
    pub fn register_on_cancel(&self, hook: Arc<dyn Fn() + Send + Sync>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.admission.is_open() {
            drop(inner);
            run_cancel_hook(hook);
        } else {
            inner.cancel_hooks.push(hook);
        }
    }

    /// A compiled helper can start a scope on the same task without a
    /// parent handle. Its caller's pending signal must still propagate,
    /// even if the helper completed without parking. Only the boundary
    /// that owns a signal may turn it into a local result.
    pub fn has_outer_interruption(&self) -> Option<Interruption> {
        scheduler_hooks().outer_interruption(self.id).or_else(|| {
            super::deadline::expired_owner()
                .filter(|id| *id != self.id)
                .map(Interruption::Targeted)
        })
    }

    /// A cancellation point that runs its operation on the calling task.
    /// Resolve a pending interruption before admitting any work or timer.
    pub(crate) fn begin_boundary(parent: Option<Arc<Self>>) -> Result<Arc<Self>, Interruption> {
        let boundary = Self::begin(parent);
        if let Some(interruption) = boundary.has_outer_interruption() {
            boundary.end();
            return Err(interruption);
        }
        Ok(boundary)
    }

    /// A timeout, cancellation handle or race has picked its winner. Stop
    /// the remaining work and wait for all cleanup. An outer signal, even
    /// one raised during that cleanup, takes precedence over the local winner.
    pub(super) fn finish_boundary(&self) -> Option<Interruption> {
        self.cancel();
        let exit = self.drain();
        self.end();
        self.has_outer_interruption().or(match exit {
            ScopeExitOutcome::Interrupted(cause) => Some(cause),
            _ => None,
        })
    }

    fn is_child_cancelled(&self, child_id: u64) -> bool {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.admission == Admission::Cancelled
            || inner.child(child_id).is_some_and(|c| c.cancelled)
    }

    /// Spawns a dynamic child task (`withScope` / `scope.spawn`).
    ///
    /// Returns `None` if admission is already closed (dropping `work`
    /// immediately on the caller without starting a child).
    pub fn spawn<F>(self: &Arc<Self>, work: F) -> Option<ChildHandle>
    where
        F: FnOnce(&ChildContext) + Send + 'static,
    {
        self.spawn_internal(false, move |ctx| {
            work(ctx);
            ChildOutcome::Value(Payload::Empty)
        })
    }

    /// Spawns a `par let` child whose return value (including any `Result::Err`)
    /// is treated as ordinary `Value` data without immediate sibling cancellation.
    pub fn spawn_par_let<T, F>(self: &Arc<Self>, work: F) -> Option<ChildHandle>
    where
        T: Send + 'static,
        F: FnOnce(&ChildContext) -> T + Send + 'static,
    {
        self.spawn_internal(false, move |ctx| {
            let value = work(ctx);
            ChildOutcome::Value(Payload::typed(value))
        })
    }

    /// Spawns a `par let ...?` child that signals immediate sibling cancellation
    /// and targeted parent interruption on `Err(e)`.
    ///
    /// If `work` already called `ctx.signal_err()` before running cleanup, the
    /// signal is idempotent and the error payload is published now upon return.
    pub fn spawn_par_let_fallible<T, E, F>(self: &Arc<Self>, work: F) -> Option<ChildHandle>
    where
        T: Send + 'static,
        E: Send + 'static,
        F: FnOnce(&ChildContext) -> Result<T, E> + Send + 'static,
    {
        self.spawn_internal(true, move |ctx| match work(ctx) {
            Ok(v) => ChildOutcome::Value(Payload::typed(v)),
            Err(e) => {
                ctx.signal_err();
                ChildOutcome::PropagatedErr(Payload::typed(e))
            }
        })
    }

    /// Spawns a child task producing a raw [`ChildOutcome`].
    pub fn spawn_internal<F>(self: &Arc<Self>, propagates_err: bool, work: F) -> Option<ChildHandle>
    where
        F: FnOnce(&ChildContext) -> ChildOutcome + Send + 'static,
    {
        self.spawn_work(
            propagates_err,
            propagates_err,
            Seat::Even,
            None,
            true,
            move |child, _| work(child),
        )
    }

    /// Spawns a stage of a stream. A later stage may close the one before it,
    /// which is its sibling. No public method lets it do so while the consumer
    /// goes on, but the deadlock search treats every stage as able to. A stage
    /// that still runs then leads to a warning and never to a wrong trap.
    pub(crate) fn spawn_stage(
        self: &Arc<Self>,
        seat: Seat,
        work: impl FnOnce(&ChildContext) + Send + 'static,
    ) -> bool {
        let child = self.spawn_work(false, true, seat, None, true, move |child, _| {
            work(child);
            ChildOutcome::Value(Payload::Empty)
        });
        child.is_some()
    }

    /// Spawns generated code that the owner may run itself while it waits.
    pub(super) fn spawn_compiled(
        self: &Arc<Self>,
        propagates_err: bool,
        work: Compiled,
    ) -> Option<ChildHandle> {
        self.spawn_generated(propagates_err, true, work)
    }

    /// The same for a child that nobody can join. Its slot is used again.
    pub(super) fn spawn_unnamed(self: &Arc<Self>, work: Compiled) -> bool {
        self.spawn_generated(false, false, work).is_some()
    }

    fn spawn_generated(
        self: &Arc<Self>,
        propagates_err: bool,
        named: bool,
        work: Compiled,
    ) -> Option<ChildHandle> {
        self.spawn_work(
            propagates_err,
            propagates_err,
            Seat::Even,
            Some(work),
            named,
            |child, work| work.map_or(ChildOutcome::Cancelled, |work| work.run(child)),
        )
    }

    fn spawn_work<F>(
        self: &Arc<Self>,
        propagates_err: bool,
        stops_siblings: bool,
        seat: Seat,
        compiled: Option<Compiled>,
        named: bool,
        work: F,
    ) -> Option<ChildHandle>
    where
        F: FnOnce(&ChildContext, Option<Compiled>) -> ChildOutcome + Send + 'static,
    {
        let place = compiled.as_ref().and_then(|_| Place::here());
        let at = Launching {
            cancelled: false,
            masked: scheduler_hooks().is_cancel_masked(),
            bounded: place.is_none(),
            parent_waits: true,
        };
        let (child_id, hold) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.admission.is_open() {
                drop(inner);
                drop((compiled, work));
                return None;
            }
            inner.live_count += 1;
            // Anything that would refuse the claim at the drain queues now.
            let hold =
                std::mem::take(&mut inner.hold_next) && admit(at) == Some(SiblingAdmission::Inline);
            let child_id = inner.add(Child {
                slot: ChildSlot::new(propagates_err),
                launch: None,
                named,
                unrecorded: true,
            });
            let source = stops_siblings
                .then(|| waits::register_canceller(self.id, child_id, self.owner_task_id));
            if let Some(child) = inner.launched(child_id) {
                child.launch = Some(Launch {
                    compiled,
                    place,
                    source,
                });
            }
            (child_id, hold)
        };

        let scope_for_child = Arc::clone(self);
        // Children inherit the parent's ambient `tasks.Pool` and stage depth.
        let inherited_ambient = crate::scope::pool::inherit_snapshot();
        let interruptible = waits::can_be_interrupted();
        let start: Start = Box::new(move |tid| {
            let (enter, launch) = {
                let mut inner = scope_for_child
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let admission = inner.admission;
                let Some(child) = inner.launched(child_id) else {
                    return;
                };
                let enter = child.slot.enter(admission, tid);
                // The owner took the launch along with the child.
                let Some(launch) = child.launch.take() else {
                    return;
                };
                (enter, launch)
            };
            let Launch {
                compiled, source, ..
            } = launch;
            let _task = waits::child_started(
                scope_for_child.owner_task_id,
                scope_for_child.id,
                tid,
                source.as_ref(),
            );
            let _external_wake = interruptible.then(waits::interruptible);
            if !enter {
                drop((compiled, work));
                scope_for_child.finish_child(child_id, ChildOutcome::Cancelled, source);
                return;
            }

            let ctx = ChildContext {
                scope: Arc::clone(&scope_for_child),
                child_id,
                task_id: tid,
            };
            let ambient_guard = inherited_ambient.map(crate::scope::pool::AmbientSnapshot::install);
            let outcome = work(&ctx, compiled);
            drop(ambient_guard);
            scope_for_child.finish_child(child_id, outcome, source);
        });
        if hold {
            self.lock().held = Some((child_id, start));
        } else {
            self.queue(child_id, start, seat);
        }

        Some(ChildHandle {
            scope_id: self.id,
            child_id,
        })
    }

    fn queue(&self, child_id: u64, start: Start, seat: Seat) {
        super::nesting::check();
        let task_id = scheduler_hooks().seat_child_task(start, seat);
        // Record task_id and catch any cancellation that raced with spawning.
        let need_cancel_notify = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let admission = inner.admission;
            let notify = inner.launched(child_id).is_some_and(|child| {
                child.unrecorded = false;
                child.slot.publish_task(admission, task_id)
            });
            inner.vacate_if_over(child_id);
            notify
        };
        if need_cancel_notify {
            scheduler_hooks().notify_task_interrupted(task_id, Interruption::Cancelled);
        }
    }

    /// Keep the next compiled child away from the workers. The caller drains
    /// this scope right after that spawn and does nothing else in between.
    pub(super) fn hold_next(&self) {
        self.lock().hold_next = true;
    }

    /// Run the held child here if this task still may, or queue it. A child
    /// cancelled in the meantime also goes through the queue, which finishes
    /// it without entering its body.
    pub(super) fn claim_held(&self) -> Option<(u64, Compiled)> {
        let (child_id, start) = self.lock().held.take()?;
        let claimed = self.claim(Some(child_id));
        if claimed.is_none() {
            self.queue(child_id, start, Seat::Even);
        }
        claimed
    }

    fn queue_held(&self) {
        let held = self.lock().held.take();
        if let Some((child_id, start)) = held {
            self.queue(child_id, start, Seat::Even);
        }
    }

    /// Delivers a targeted interruption (`Interruption::Targeted(self.id)`) to
    /// this scope's owning task **only** while the scope is still active on
    /// that task (`owner_active == true`).
    ///
    /// Synchronizes under `self.inner` against [`Self::drain`] / [`Self::end`]
    /// so a delayed timer or cancellation thread can never insert a ghost
    /// targeted interruption after the scope has already exited and consumed
    /// its `ScopeId`.
    pub fn notify_owner_targeted(&self) {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.owner_active {
            scheduler_hooks()
                .notify_task_interrupted(self.owner_task_id, Interruption::Targeted(self.id));
        }
    }

    /// Signals a `par let ...?` child failure immediately under the scope lock,
    /// closing admission, cancelling unfinished siblings, and delivering a
    /// targeted interruption to the parent task.
    ///
    /// Does **not** mark the child finished or publish its error payload yet;
    /// the child continues to run cleanup and calls [`Self::finish_child`] when
    /// terminal.
    pub fn signal_child_err_only(&self, child_id: u64) {
        let (won_first, cancellation) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (eligible, already_signalled) = inner
                .child_mut(child_id)
                .map(|c| {
                    if !c.propagates_err {
                        return (false, false);
                    }
                    let prev = c.signalled_err;
                    c.signalled_err = true;
                    (true, prev)
                })
                .unwrap_or((false, false));

            if !eligible || already_signalled {
                return;
            }

            let won_first = if inner.first_error.is_none() {
                // A child on the owner's task gave up its entry in the wait
                // graph. Its failure can now wake the scope's other tasks.
                let on_owner = inner
                    .child(child_id)
                    .is_some_and(|slot| slot.runner == Runner::Owner);
                let cancellation = on_owner
                    .then(|| waits::register_canceller(self.id, child_id, self.owner_task_id));
                inner.first_error = Some(FirstErrorSlot::Child {
                    child_id,
                    cancellation,
                    payload: None,
                });
                true
            } else {
                inner
                    .secondary_errors
                    .push(SecondaryErrorInfo::Child(child_id));
                false
            };

            (won_first, inner.cancel_children(Some(child_id)))
        };
        cancellation.notify(self, won_first);
    }

    /// Signals a propagated error from the parent task, competing fairly under
    /// the same scope lock as `par let ...?` children.
    ///
    /// Returns `true` if the parent error won `first_error`, `false` if a child
    /// failure was already recorded first (in which case `payload` is dropped
    /// and a secondary diagnostic entry is recorded).
    pub fn signal_parent_err(&self, payload: Payload) -> bool {
        let (won_first, cancellation) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let won_first = if inner.first_error.is_none() {
                inner.first_error = Some(FirstErrorSlot::Parent {
                    payload: Some(payload),
                });
                true
            } else {
                inner.secondary_errors.push(SecondaryErrorInfo::Parent);
                false
            };

            (won_first, inner.cancel_children(None))
        };
        cancellation.notify(self, false);
        won_first
    }

    pub(super) fn finish_child(
        &self,
        child_id: u64,
        mut outcome: ChildOutcome,
        source: Option<waits::Canceller>,
    ) {
        // A join may return a local graph to another worker as soon as
        // the slot is marked finished. Drain before taking the scope lock.
        crate::arc::cycles::before_join();
        let (join_waiters, drain_waiters) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());

            if let Some(FirstErrorSlot::Child {
                child_id: winner_id,
                cancellation,
                payload: slot_payload,
            }) = &mut inner.first_error
                && *winner_id == child_id
            {
                if source.is_some() {
                    *cancellation = source;
                }
                if let ChildOutcome::PropagatedErr(err_payload) =
                    std::mem::replace(&mut outcome, ChildOutcome::Cancelled)
                {
                    *slot_payload = Some(err_payload);
                    outcome = ChildOutcome::PropagatedErr(Payload::Empty);
                }
            }

            let mut join_waiters = Vec::new();
            let mut newly_finished = false;
            if let Some(slot) = inner.child_mut(child_id) {
                if !slot.finished {
                    slot.finished = true;
                    slot.outcome = outcome;
                    newly_finished = true;
                }
                join_waiters.append(&mut slot.join_waiters);
            }
            if newly_finished {
                inner.live_count = inner.live_count.saturating_sub(1);
                inner.vacate_if_over(child_id);
            }

            // Deadlock detection tracks possible cancellation sources in
            // the wait graph. No sibling needs a spurious wake on success.
            let drain_waiters = if inner.live_count == 0 {
                std::mem::take(&mut inner.drain_waiters)
            } else {
                Vec::new()
            };

            (join_waiters, drain_waiters)
        };

        let hooks = scheduler_hooks();
        for w in join_waiters {
            hooks.wake_waiter(&w);
        }
        for w in drain_waiters {
            hooks.wake_waiter(&w);
        }
    }

    /// Joins a child handle, parking cancellably until the child finishes or
    /// the calling task is interrupted (including by a failing sibling in this
    /// scope).
    pub fn join(&self, handle: ChildHandle) -> JoinOutcome {
        assert_eq!(
            handle.scope_id, self.id,
            "cannot join child handle belonging to a different scope"
        );
        let hooks = scheduler_hooks();
        let me = hooks.current_task_id();

        loop {
            let masked = hooks.is_cancel_masked();
            if !masked && let Some(intr) = hooks.check_interruption() {
                return JoinOutcome::Interrupted(intr);
            }

            let (waiter, dependency) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                // If another sibling already recorded first_error on this scope
                // and cancellation is not masked, wake parent immediately to
                // drain rather than staying blocked on a slow sibling.
                if !masked && inner.first_error.is_some() && me == self.owner_task_id {
                    return JoinOutcome::Interrupted(Interruption::Targeted(self.id));
                }

                let cancelled = inner.admission == Admission::Cancelled;
                let Some(slot) = inner.child_mut(handle.child_id) else {
                    return JoinOutcome::Cancelled;
                };

                if slot.finished {
                    slot.outcome_taken = true;
                    let taken = std::mem::replace(&mut slot.outcome, ChildOutcome::Cancelled);
                    return match taken {
                        ChildOutcome::Value(p) => JoinOutcome::Value(p),
                        ChildOutcome::PropagatedErr(p) => JoinOutcome::PropagatedErr(p),
                        ChildOutcome::Cancelled | ChildOutcome::Pending => JoinOutcome::Cancelled,
                    };
                }

                let w = hooks.create_waiter();
                slot.join_waiters.push(w);
                (w, slot.task_id.filter(|_| !cancelled))
            };

            let dependency = dependency
                .map(|child| waits::waiting_for_children(waiter, self.id, vec![child], false));
            let res = hooks.park_waiter(&waiter, /* respect_cancel = */ !masked);
            hooks.retire_waiter(&waiter);
            drop(dependency);

            // Unlink retired waiter.
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(slot) = inner.child_mut(handle.child_id) {
                    slot.join_waiters.retain(|w| w != &waiter);
                }
            }

            if !masked && let WaitResult::Interrupted(intr) = res {
                return JoinOutcome::Interrupted(intr);
            }
        }
    }

    /// Typed convenience wrapper over [`Self::join`].
    pub fn join_typed<T: Send + 'static>(&self, handle: ChildHandle) -> Result<T, JoinOutcome> {
        match self.join(handle) {
            JoinOutcome::Value(payload) => match payload.into_typed::<T>() {
                Ok(v) => Ok(v),
                Err(p) => Err(JoinOutcome::Value(p)),
            },
            other => Err(other),
        }
    }

    /// Take a child that no worker has started, for a parent that would only
    /// wait. Without an ID, take the oldest one. The caller has closed
    /// admission as a drain does. A masked or interrupted parent leaves its children alone.
    pub(super) fn claim(&self, child: Option<u64>) -> Option<(u64, Compiled)> {
        let hooks = scheduler_hooks();
        if let Some(id) = child {
            // The usual read finds a child that has already started.
            self.lock().launched(id)?.launch.as_ref()?;
        }
        if hooks.current_task_id() != self.owner_task_id
            || hooks.is_cancel_masked()
            || hooks.check_interruption().is_some()
        {
            return None;
        }
        let (id, launch) = {
            let mut inner = self.lock();
            if inner.first_error.is_some() {
                return None;
            }
            loop {
                let id = child.unwrap_or(inner.next_claim as u64 + 1);
                if child.is_none() {
                    inner.next_claim += 1;
                }
                let admission = inner.admission;
                let next = inner.launched(id)?;
                let here = next
                    .launch
                    .as_ref()
                    .and_then(|launch| launch.place.as_ref())
                    .is_some_and(Place::is_current);
                if here && next.slot.claim(admission) {
                    break (id, next.launch.take()?);
                }
                if child.is_some() {
                    return None;
                }
            }
        };
        // The owner cannot wait for an error that only it can raise.
        drop(launch.source);
        launch.compiled.map(|work| (id, work))
    }

    pub(super) fn has_children(&self) -> bool {
        !self.lock().children.is_empty()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ScopeInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Refuse new children and close services. An explicit cancel already
    /// signalled the children, including any pending registration in spawn.
    pub(super) fn close(&self) {
        let _mask = CancelMaskGuard::enter();
        let cancel_hooks = {
            let mut inner = self.lock();
            inner.admission.close();
            std::mem::take(&mut inner.cancel_hooks)
        };
        for hook in cancel_hooks {
            run_cancel_hook(hook);
        }
    }

    /// Close admission and wait for every child to finish cleanup. A normal
    /// exit lets children finish. An error or outer cancellation requests
    /// cancellation first. Neither can bypass this wait.
    pub fn drain(&self) -> ScopeExitOutcome {
        let _mask = CancelMaskGuard::enter();
        self.close();
        self.queue_held();
        let hooks = scheduler_hooks();

        // A nested function can own a separate scope without an explicit
        // parent handle. Even while masked, its owner must forward an outer
        // interruption to children that could be waiting on the owner itself.
        // Never leave until cleanup finishes. Once cancellation has been
        // sent, ignore its sticky signal so draining cannot spin.
        let mut forwarded = None;
        loop {
            let (waiter, dependencies, policy) = {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.live_count == 0 {
                    break;
                }
                let w = hooks.create_waiter();
                inner.drain_waiters.push(w);
                if inner.admission == Admission::Cancelled || inner.first_error.is_some() {
                    (w, Vec::new(), WaitPolicy::IgnoreCancellation)
                } else {
                    let dependencies = inner
                        .children
                        .iter()
                        .filter(|c| !c.slot.finished)
                        .filter_map(|c| c.slot.task_id)
                        .collect();
                    (w, dependencies, WaitPolicy::ForwardToChildren)
                }
            };
            let dependency = (!dependencies.is_empty())
                .then(|| waits::waiting_for_children(waiter, self.id, dependencies, true));
            let wake = hooks.park_with_policy(&waiter, policy);
            hooks.retire_waiter(&waiter);
            drop(dependency);
            {
                let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                inner.drain_waiters.retain(|w| w != &waiter);
            }
            if let WaitResult::Interrupted(intr) = wake
                && intr != Interruption::Targeted(self.id)
            {
                forwarded = Some(intr);
                self.cancel();
            }
        }

        // All children are now terminal (`live_count == 0`) and their cleanup
        // has finished. Disarm `owner_active` BEFORE consuming this scope's
        // targeted interruption so no delayed timer/cancel thread can insert a
        // ghost `Targeted(self.id)` after exit.
        let (winning_error, unused_payloads) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.owner_active = false;
            let winning = match inner.first_error.take() {
                Some(FirstErrorSlot::Parent { payload }) => payload,
                Some(FirstErrorSlot::Child { payload, .. }) => payload,
                None => None,
            };
            let mut unused = Vec::new();
            for Child { slot, .. } in &mut inner.children {
                if !slot.outcome_taken {
                    slot.outcome_taken = true;
                    let taken = std::mem::replace(&mut slot.outcome, ChildOutcome::Cancelled);
                    match taken {
                        ChildOutcome::Value(p) | ChildOutcome::PropagatedErr(p) => {
                            unused.push(p);
                        }
                        ChildOutcome::Cancelled | ChildOutcome::Pending => {}
                    }
                }
            }
            (winning, unused)
        };

        // Drop unused child payloads outside the lock.
        drop(unused_payloads);

        // Consume ONLY this scope's targeted interruption; leave ancestor
        // cancellation and outer targeted interruptions intact!
        hooks.consume_targeted_interrupt(self.id);

        // Ancestor cancellation overrides both normal exit and local failures
        // (`guide/src/green-threads.md#failure-propagation-and-immediate-sibling-cancellation`).
        if let Some(outer_intr) = self.has_outer_interruption().or(forwarded) {
            drop(winning_error);
            return ScopeExitOutcome::Interrupted(outer_intr);
        }

        match winning_error {
            Some(err_payload) => ScopeExitOutcome::Error(err_payload),
            None => ScopeExitOutcome::Normal,
        }
    }

    /// Marks the scope inactive on its owner task and unlinks it from its
    /// parent's child-scope table.
    pub fn end(&self) {
        // A completed drain already consumed this signal after closing
        // delivery. Only a boundary that skipped the body can still own it.
        let was_active = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut inner.owner_active, false)
        };
        if was_active {
            scheduler_hooks().consume_targeted_interrupt(self.id);
        }
        if let Some(ref p) = self.parent {
            let mut p_inner = p.inner.lock().unwrap_or_else(|e| e.into_inner());
            p_inner
                .child_scopes
                .retain(|w| w.upgrade().is_some_and(|s| s.id != self.id));
        }
    }
}

/// Executes `body` inside a structured `withScope` boundary and waits for all
/// admitted children before returning.
pub fn with_scope<R, F>(parent: Option<Arc<Scope>>, body: F) -> Result<R, ScopeExitOutcome>
where
    F: FnOnce(&Arc<Scope>) -> R,
{
    let scope = Scope::begin(parent);
    let result = body(&scope);
    let exit = scope.drain();
    scope.end();
    match exit {
        ScopeExitOutcome::Normal => Ok(result),
        other => Err(other),
    }
}

// ---------------------------------------------------------------------------
// C ABI exports matching `finch_abi::symbols`
// ---------------------------------------------------------------------------

/// Opaque C ABI handle for a [`Scope`].
pub struct RtScope {
    pub(crate) scope: Arc<Scope>,
    // A child records its error separately so cancellation can start before
    // its stack cleanup finishes. Parent and inline calls have no such slot.
    pub(super) child_error: Option<(u64, Mutex<Option<Payload>>)>,
    // Stable lazy join slots are owned by this C scope, including unread
    // results from children executed on the caller's stack.
    pub(super) par_slots: Mutex<Vec<Arc<super::owned_par::RtOwnedParTask>>>,
}

impl RtScope {
    pub(crate) fn from_arc(scope: Arc<Scope>) -> Self {
        Self {
            scope,
            child_error: None,
            par_slots: Mutex::new(Vec::new()),
        }
    }
}

/// Opaque C ABI handle for a registered child task.
pub struct RtChild {
    handle: ChildHandle,
}

/// Invokes an optional C destructor `drop_fn(ptr)` once (used on rejected spawns).
///
/// # Safety
/// When `drop_fn` is `Some`, caller guarantees `ptr` satisfies `drop_fn`'s contract.
// KANI: proof_scope_spawn_ctx_single_drop_and_par_task
pub(crate) unsafe fn invoke_opt_drop_u8(
    drop_fn: Option<unsafe extern "C" fn(*mut u8)>,
    ptr: *mut u8,
) {
    if let Some(f) = drop_fn {
        // SAFETY: Caller guarantees `f(ptr)` is valid to clean up `ptr` once.
        // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
        unsafe { f(ptr) };
    }
}

/// Writes `val` into `out` when `out` is non-null.
///
/// # Safety
/// If `out` is non-null, it must point to writable aligned `usize` storage.
// KANI: proof_scope_c_abi_handle_and_null_guards
pub(crate) unsafe fn write_opt_usize(out: *mut usize, val: usize) {
    if !out.is_null() {
        // SAFETY: Caller guarantees `out` is valid for writes when non-null.
        // KANI: proof_scope_c_abi_handle_and_null_guards
        unsafe { *out = val };
    }
}

/// Computes the 16-byte-aligned `Layout` for `rt_alloc_raw` / `rt_free_raw`.
pub(crate) fn raw_alloc_layout(size: usize) -> Option<std::alloc::Layout> {
    let alloc_size = size.max(16);
    std::alloc::Layout::from_size_align(alloc_size, 16).ok()
}

/// C ABI child entry trampoline signature:
/// `(ctx, scope, child_id, out_payload) -> CallStatus (0=Ok, 1=Err, 2=Cancel)`.
// KANI: proof_scope_c_abi_handle_and_null_guards
pub type RtChildEntryFn = unsafe extern "C" fn(
    ctx: *mut u8,
    scope: *mut RtScope,
    child_id: u64,
    out_payload: *mut usize,
) -> u8;

/// Begins a new structured scope (`finch_abi::symbols::RT_SCOPE_BEGIN`).
///
/// # Safety
/// `parent` must either be null or a valid live pointer returned by
/// `rt_scope_begin` that has not yet been passed to `rt_scope_end`.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_begin(parent: *mut RtScope) -> *mut RtScope {
    let parent_arc = if parent.is_null() {
        None
    } else {
        // SAFETY: Caller guarantees `parent` is a live `RtScope` pointer.
        // KANI: proof_scope_c_abi_handle_and_null_guards
        let parent_ref = unsafe { &*parent };
        Some(Arc::clone(&parent_ref.scope))
    };
    let scope = Scope::begin(parent_arc);
    Box::into_raw(Box::new(RtScope::from_arc(scope)))
}

/// Spawns a child task inside `scope` (`finch_abi::symbols::RT_SCOPE_SPAWN`).
///
/// Returns null if admission is already closed (invoking `drop_ctx` if
/// provided).
///
/// # Safety
/// - `scope` must be a valid live pointer returned by `rt_scope_begin`.
/// - `entry` must be a valid function pointer following [`RtChildEntryFn`].
/// - `ctx` must remain valid for the child's execution (or until `drop_ctx` runs)
///   and be safe to transfer to another thread.
// KANI: proof_scope_spawn_ctx_single_drop_and_par_task
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_spawn(
    scope: *mut RtScope,
    entry: RtChildEntryFn,
    ctx: *mut u8,
    drop_ctx: Option<unsafe extern "C" fn(*mut u8)>,
    propagates_err: u8,
) -> *mut RtChild {
    if scope.is_null() {
        // SAFETY: Caller guarantees `drop_ctx` is valid to clean up `ctx`.
        // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
        unsafe { invoke_opt_drop_u8(drop_ctx, ctx) };
        return std::ptr::null_mut();
    }
    // SAFETY: Caller guarantees `scope` is a live `RtScope` pointer.
    // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
    let scope_arc = Arc::clone(unsafe { &(*scope).scope });

    // SAFETY: Finch handoff rules guarantee `ctx` captures are `Send` or
    // exclusively transferred before `rt_scope_spawn`, and `drop_ctx` (when
    // `Some`) releases `ctx` once after `entry` or on admission refusal.
    // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
    let send_ctx = unsafe { super::owned_par::Pack::from_optional(ctx, drop_ctx) };

    let scope_for_raw = Arc::clone(&scope_arc);
    let handle = scope_arc.spawn_internal(propagates_err != 0, move |child_ctx| {
        let mut stack_scope = RtScope::from_arc(Arc::clone(&scope_for_raw));
        let mut out_payload: usize = 0;
        let ptr = send_ctx.as_ptr();
        // If `entry` finishes, `Drop` on `send_ctx` releases `ctx` once.
        // SAFETY: Caller guarantees `entry` and `ptr` satisfy the C ABI contract,
        // and `stack_scope` remains live on this frame until `entry` returns.
        // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
        let status_raw = unsafe {
            entry(
                ptr,
                &raw mut stack_scope,
                child_ctx.child_id(),
                &mut out_payload,
            )
        };
        drop(stack_scope);
        // Ensure `send_ctx` is dropped before returning outcome.
        drop(send_ctx);

        match CallStatus::from_u8(status_raw) {
            Some(CallStatus::Ok) => ChildOutcome::Value(Payload::raw(out_payload, None)),
            Some(CallStatus::Err) => {
                if propagates_err != 0 {
                    child_ctx.signal_err();
                    ChildOutcome::PropagatedErr(Payload::raw(out_payload, None))
                } else {
                    ChildOutcome::Value(Payload::raw(out_payload, None))
                }
            }
            Some(CallStatus::Cancel) | None => ChildOutcome::Cancelled,
        }
    });

    match handle {
        Some(h) => Box::into_raw(Box::new(RtChild { handle: h })),
        None => std::ptr::null_mut(),
    }
}

/// Joins a spawned child handle (`finch_abi::symbols::RT_TASK_JOIN`).
///
/// Writes the child payload into `out_value` when non-null and returns a
/// [`CallStatus`] discriminant (`0 = Ok`, `1 = Err`, `2 = Cancel`).
///
/// # Safety
/// - `scope` must be a valid live `RtScope` pointer.
/// - `child` must be a valid live `RtChild` pointer belonging to `scope`; this
///   call consumes and frees `child` when the join returns `Ok` or `Err`.
/// - `out_value`, if non-null, must point to writable aligned `usize` storage.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_task_join(
    scope: *mut RtScope,
    child: *mut RtChild,
    out_value: *mut usize,
) -> u8 {
    if scope.is_null() || child.is_null() {
        return CallStatus::Cancel.as_u8();
    }
    // SAFETY: Caller guarantees `scope` and `child` are valid live pointers.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    let scope_ref = unsafe { &(*scope).scope };
    // SAFETY: Caller guarantees `child` is a valid live pointer.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    let handle = unsafe { (*child).handle };

    match scope_ref.join(handle) {
        JoinOutcome::Value(payload) => {
            // SAFETY: Caller guarantees `out_value` is valid for writes when non-null.
            // KANI: proof_scope_c_abi_handle_and_null_guards
            unsafe { write_opt_usize(out_value, payload.into_raw_word()) };
            // SAFETY: Child join completed; reclaim `RtChild` box.
            // KANI: proof_scope_c_abi_handle_and_null_guards
            unsafe { drop(Box::from_raw(child)) };
            CallStatus::Ok.as_u8()
        }
        JoinOutcome::PropagatedErr(payload) => {
            // SAFETY: Caller guarantees `out_value` is valid for writes when non-null.
            // KANI: proof_scope_c_abi_handle_and_null_guards
            unsafe { write_opt_usize(out_value, payload.into_raw_word()) };
            // SAFETY: Child join completed; reclaim `RtChild` box.
            // KANI: proof_scope_c_abi_handle_and_null_guards
            unsafe { drop(Box::from_raw(child)) };
            CallStatus::Err.as_u8()
        }
        JoinOutcome::Cancelled => {
            // SAFETY: Child finished cancelled; reclaim `RtChild` box.
            // KANI: proof_scope_c_abi_handle_and_null_guards
            unsafe { drop(Box::from_raw(child)) };
            CallStatus::Cancel.as_u8()
        }
        JoinOutcome::Interrupted(_) => {
            // SAFETY: Join interrupted; caller will proceed to scope drain and
            // will not reuse `child`.
            // KANI: proof_scope_c_abi_handle_and_null_guards
            unsafe { drop(Box::from_raw(child)) };
            CallStatus::Cancel.as_u8()
        }
    }
}

/// Signals a `par let ...?` failure (`finch_abi::symbols::RT_SCOPE_SIGNAL_ERR`).
///
/// If `child_id == 0`, signals a parent-originated propagated error with
/// `err_payload`. Otherwise signals a child-originated failure immediately
/// (cancelling siblings and interrupting the parent before child cleanup).
///
/// # Safety
/// `scope` must be a valid live pointer returned by `rt_scope_begin`.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_signal_err(
    scope: *mut RtScope,
    child_id: u64,
    err_payload: usize,
) {
    if scope.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `scope` is a live `RtScope` pointer.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    let scope_ref = unsafe { &(*scope).scope };
    if child_id == 0 {
        let _ = scope_ref.signal_parent_err(Payload::raw(err_payload, None));
    } else {
        scope_ref.signal_child_err_only(child_id);
    }
}

/// Requests cancellation of all unfinished children in `scope`
/// (`finch_abi::symbols::RT_SCOPE_CANCEL`).
///
/// # Safety
/// `scope` must be a valid live pointer returned by `rt_scope_begin`.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_cancel(scope: *mut RtScope) {
    if scope.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `scope` is a live `RtScope` pointer.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    let scope_ref = unsafe { &(*scope).scope };
    scope_ref.cancel();
}

/// Drains `scope` with cancellation masked until `live_count == 0`
/// (`finch_abi::symbols::RT_SCOPE_DRAIN`).
///
/// Returns `CallStatus::Ok` (0) on normal drain, `CallStatus::Err` (1) if a
/// propagated error won (writing its payload to `out_err` if non-null), or
/// `CallStatus::Cancel` (2) if ancestor cancellation won.
///
/// # Safety
/// - `scope` must be a valid live pointer returned by `rt_scope_begin`.
/// - `out_err`, if non-null, must point to writable aligned `usize` storage.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_drain(scope: *mut RtScope, out_err: *mut usize) -> u8 {
    if scope.is_null() {
        return CallStatus::Ok.as_u8();
    }
    // SAFETY: Caller guarantees `scope` is a live `RtScope` pointer.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    let scope_ref = unsafe { &(*scope).scope };
    match scope_ref.drain() {
        ScopeExitOutcome::Normal => CallStatus::Ok.as_u8(),
        ScopeExitOutcome::Error(payload) => {
            // No destination means a discarded failure. Keep the raw
            // payload armed so its type-specific destructor runs here.
            if !out_err.is_null() {
                // SAFETY: The caller supplied a valid, exclusive word.
                // KANI: proof_scope_c_abi_handle_and_null_guards
                unsafe { write_opt_usize(out_err, payload.into_raw_word()) };
            }
            CallStatus::Err.as_u8()
        }
        ScopeExitOutcome::Interrupted(_) => CallStatus::Cancel.as_u8(),
    }
}

/// Unlinks and destroys a drained scope handle (`finch_abi::symbols::RT_SCOPE_END`).
///
/// # Safety
/// `scope` must be null or a valid pointer returned by `rt_scope_begin` that
/// has not already been passed to `rt_scope_end`.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_end(scope: *mut RtScope) {
    if scope.is_null() {
        return;
    }
    // SAFETY: Caller transfers ownership of `RtScope` allocated by `rt_scope_begin`.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    let boxed = unsafe { Box::from_raw(scope) };
    boxed.scope.end();
}

/// Allocates a zero-initialized 16-byte-aligned raw buffer of `size` bytes for
/// compiler-generated task argument packs and heap outcome records.
// KANI: proof_scope_raw_alloc_free_alignment_and_zeroing
#[unsafe(no_mangle)]
pub extern "C" fn rt_alloc_raw(size: usize) -> *mut u8 {
    let Some(layout) = raw_alloc_layout(size) else {
        std::process::abort();
    };
    // SAFETY: `layout` has non-zero size and power-of-two alignment 16.
    // KANI: proof_scope_raw_alloc_free_alignment_and_zeroing
    let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
    if ptr.is_null() {
        std::alloc::handle_alloc_error(layout);
    }
    ptr
}

/// Frees a buffer previously allocated by [`rt_alloc_raw`] with the same `size`.
///
/// # Safety
/// `ptr` must be null or a pointer returned by [`rt_alloc_raw`] with matching `size`.
// KANI: proof_scope_raw_alloc_free_alignment_and_zeroing
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_free_raw(ptr: *mut u8, size: usize) {
    if ptr.is_null() {
        return;
    }
    let Some(layout) = raw_alloc_layout(size) else {
        std::process::abort();
    };
    // SAFETY: Caller guarantees `ptr` was allocated by `rt_alloc_raw(size)`.
    // KANI: proof_scope_raw_alloc_free_alignment_and_zeroing
    unsafe { std::alloc::dealloc(ptr, layout) };
}

/// Announce that the owner drains `scope` right after its next spawn, so the
/// child can wait for that drain instead of a worker.
///
/// # Safety
/// `scope` must be null or a valid live `RtScope` pointer.
// SAFETY: The generated caller borrows its open scope for this call only.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_hold_next(scope: *mut RtScope) {
    // SAFETY: The caller supplies a live scope or null.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    if let Some(scope) = unsafe { scope.as_ref() } {
        scope.scope.hold_next();
    }
}

/// Spawns a zero-arg `ThreeExit` void Finch closure (`scope.spawn { ... }`).
/// This operation has no caller-visible join handle. The enclosing scope
/// supervises the child and drains its outcome directly. Return `Cancel`
/// when admission is closed or the parent is already interrupted.
///
/// # Safety
/// - `scope` must be null or a valid live `RtScope` pointer.
/// - `fn_ptr` must be a compiled `ThreeExit` closure entrypoint `(outcome, env) -> u8`.
/// - Caller transfers one strong reference to `env_ptr` (null for captureless).
// SAFETY: The transfer contract matches Pack and the generated closure entry.
// KANI: proof_par_result_ownership
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_spawn_closure_void(
    scope: *mut RtScope,
    fn_ptr: unsafe extern "C" fn(*mut u8, *mut u8) -> u8,
    env_ptr: *mut u8,
) -> u8 {
    // SAFETY: An unstarted closure owns one strong environment reference.
    // KANI: proof_par_result_ownership
    unsafe extern "C" fn release_env(ptr: *mut u8) {
        // SAFETY: The caller transferred one ARC claim or a null handle.
        // KANI: proof_par_result_ownership
        unsafe { crate::arc::header::rt_rc_dec(ptr.cast()) };
    }
    // SAFETY: The caller transfers the sendable environment and guarantees
    // the entry takes responsibility for it once invoked.
    // KANI: proof_par_result_ownership
    let env = unsafe { super::owned_par::Pack::new(env_ptr, release_env) };
    // Take ownership before checking. A skipped body must still release
    // the captures the parent transferred to the spawn.
    if crate::sched::worker::current_task_cancelled() {
        return CallStatus::Cancel.as_u8();
    }
    // SAFETY: A non-null parent is live for the duration of admission.
    // KANI: proof_par_result_ownership
    let Some(scope) = (unsafe { scope.as_ref() }) else {
        return CallStatus::Cancel.as_u8();
    };
    let work = Compiled::Closure { entry: fn_ptr, env };
    if scope.scope.spawn_unnamed(work) {
        CallStatus::Ok.as_u8()
    } else {
        CallStatus::Cancel.as_u8()
    }
}

/// Opaque handle bundling a spawned `par let` child with a strong reference to its
/// owning [`Scope`] so 1-argument `rt_par_join_raw(task, out_value)` can join it.
pub struct RtParTask {
    scope: Arc<Scope>,
    child: *mut RtChild,
}

/// Spawns a `par let` child on `scope` and returns a self-contained [`RtParTask`].
///
/// # Safety
/// Same requirements as [`rt_scope_spawn`].
// KANI: proof_scope_spawn_ctx_single_drop_and_par_task
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_par_spawn_raw(
    scope: *mut RtScope,
    entry: RtChildEntryFn,
    ctx: *mut u8,
    drop_ctx: Option<unsafe extern "C" fn(*mut u8)>,
    propagates_err: u8,
) -> *mut RtParTask {
    if scope.is_null() {
        // SAFETY: Caller guarantees `drop_ctx` cleans up `ctx`.
        // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
        unsafe { invoke_opt_drop_u8(drop_ctx, ctx) };
        return std::ptr::null_mut();
    }
    // SAFETY: Caller guarantees `scope` is a valid live `RtScope`.
    // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
    let scope_arc = Arc::clone(unsafe { &(*scope).scope });
    // SAFETY: Caller guarantees all arguments satisfy `rt_scope_spawn`.
    // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
    let child = unsafe { rt_scope_spawn(scope, entry, ctx, drop_ctx, propagates_err) };
    if child.is_null() {
        return std::ptr::null_mut();
    }
    Box::into_raw(Box::new(RtParTask {
        scope: scope_arc,
        child,
    }))
}

/// Joins a [`RtParTask`] produced by [`rt_par_spawn_raw`], writing the child
/// payload word to `out_value` and freeing the handle.
///
/// # Safety
/// - `task` must be null or a valid pointer returned by [`rt_par_spawn_raw`] not yet joined.
/// - `out_value`, if non-null, must point to writable `usize` storage.
// KANI: proof_scope_spawn_ctx_single_drop_and_par_task
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_par_join_raw(task: *mut RtParTask, out_value: *mut usize) -> u8 {
    if task.is_null() {
        return CallStatus::Cancel.as_u8();
    }
    // SAFETY: Caller transfers ownership of `RtParTask` from `rt_par_spawn_raw`.
    // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
    let boxed = unsafe { Box::from_raw(task) };
    let mut raw_scope = RtScope::from_arc(boxed.scope);
    // SAFETY: `raw_scope` and `boxed.child` are valid live handles for this join.
    // KANI: proof_scope_spawn_ctx_single_drop_and_par_task
    unsafe { rt_task_join(&mut raw_scope, boxed.child, out_value) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn child_ids_keep_their_slot_after_growth_and_out_of_order_joins() {
        let result = with_scope(None, |scope| {
            let mut pending = Vec::new();
            for id in 1..=40_u64 {
                let handle = scope.spawn_par_let(|child| child.child_id()).unwrap();
                assert_eq!(handle.child_id, id);
                if id % 5 == 0 {
                    assert_eq!(scope.join_typed::<u64>(handle).ok(), Some(id));
                } else {
                    pending.push(handle);
                }
            }
            let mut invalid = pending[0];
            for id in [0, 41, u64::MAX] {
                invalid.child_id = id;
                assert!(matches!(scope.join(invalid), JoinOutcome::Cancelled));
            }
            for handle in pending.into_iter().rev() {
                assert_eq!(scope.join_typed::<u64>(handle).ok(), Some(handle.child_id));
            }
        });
        assert!(result.is_ok());
    }

    #[test]
    fn a_child_without_a_name_gives_its_slot_back() {
        let child = |named| Child {
            slot: ChildSlot::new(false),
            launch: None,
            named,
            unrecorded: true,
        };
        let scope = Scope::begin(None);
        let mut inner = scope.lock();
        assert_eq!((inner.add(child(false)), inner.add(child(true))), (1, 2));
        // The child ends first, and then the owner records its task.
        for id in [1, 2] {
            inner.child_mut(id).unwrap().finished = true;
            inner.vacate_if_over(id);
            assert!(!inner.vacant.contains(&id));
            inner.launched(id).unwrap().unrecorded = false;
            inner.vacate_if_over(id);
        }
        assert_eq!(inner.vacant, [1]);
        assert_eq!((inner.add(child(false)), inner.add(child(false))), (1, 3));
        assert!(!inner.child(1).unwrap().finished);
        // Now the other way round.
        inner.launched(3).unwrap().unrecorded = false;
        inner.vacate_if_over(3);
        assert!(inner.vacant.is_empty());
        inner.child_mut(3).unwrap().finished = true;
        inner.vacate_if_over(3);
        assert_eq!(inner.vacant, [3]);
    }

    #[test]
    fn closed_admission_rejects_new_work_and_preserves_cancellation() {
        let normal = Scope::begin(None);
        assert!(matches!(normal.drain(), ScopeExitOutcome::Normal));
        assert!(!normal.is_cancelled());
        assert!(normal.spawn(|_| {}).is_none());
        normal.end();

        for cancel_first in [false, true] {
            let scope = Scope::begin(None);
            if cancel_first {
                scope.cancel();
            }
            assert!(scope.signal_parent_err(Payload::Empty));
            assert_eq!(scope.is_cancelled(), cancel_first);
            assert!(scope.spawn(|_| {}).is_none());
            scope.cancel();
            assert!(scope.is_cancelled());
            assert!(matches!(
                scope.drain(),
                ScopeExitOutcome::Error(Payload::Empty)
            ));
            assert!(scope.is_cancelled());
            assert!(scope.spawn(|_| {}).is_none());
            scope.end();
        }
    }

    #[test]
    fn scope_normal_drain_waits_for_started_children_without_cancelling_them() {
        let started = Arc::new(Barrier::new(4));
        let finished = Arc::new(AtomicUsize::new(0));
        let cancelled = Arc::new(AtomicBool::new(false));

        let res = with_scope(None, |scope| {
            for _ in 0..3 {
                let b = Arc::clone(&started);
                let fin = Arc::clone(&finished);
                let canc = Arc::clone(&cancelled);
                scope.spawn(move |ctx| {
                    b.wait();
                    std::thread::sleep(Duration::from_millis(10));
                    if ctx.is_cancelled() || scheduler_hooks().check_interruption().is_some() {
                        canc.store(true, Ordering::SeqCst);
                    }
                    fin.fetch_add(1, Ordering::SeqCst);
                });
            }
            // Wait until every child is actively running (`slot.started == true`),
            // then return normally without cancelling the scope.
            started.wait();
            77usize
        });

        assert_eq!(res.unwrap(), 77);
        assert!(!cancelled.load(Ordering::SeqCst));
        assert_eq!(finished.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn scope_drain_fires_cancel_hooks_on_normal_exit() {
        let hook_fired = Arc::new(AtomicBool::new(false));
        let hf = Arc::clone(&hook_fired);
        let res = with_scope(None, |scope| {
            scope.register_on_cancel(Arc::new(move || {
                hf.store(true, Ordering::SeqCst);
            }));
            "ok"
        });
        assert_eq!(res.unwrap(), "ok");
        assert!(hook_fired.load(Ordering::SeqCst));
    }
}
