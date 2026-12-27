//! A parent can run a child it is waiting for when no worker has started it.
//!
//! The compiled entry and its captures stay in the child's slot. Under the
//! scope lock either a worker or the waiting parent takes them. The other one
//! finds nothing to do. Generated code makes the call between
//! [`rt_scope_claim_next`] or [`rt_par_claim`] and [`rt_claim_finish`], so no
//! runtime frame stays below the child and its stack can still grow.
//!
//! Children started by Rust code keep their work in the queue. A parent never
//! claims a child launched under other scoped values, another deadline or a
//! pool, because the child must see the context of its launch.

use std::sync::{Arc, Mutex};

use finch_abi::CallStatus;

use super::context::Snapshot;
use super::deadline::{self, Deadline};
use super::origins::{Note, Origin};
use super::owned_par::{Discard, Pack, RtOwnedParTask, finish_outcome};
use super::scope::{ChildContext, ChildOutcome, Payload, RtChildEntryFn, RtScope, Scope};
use crate::sync::actor::{inline_enter, rt_actor_inline_exit, waits};
use crate::sync::bridge::scheduler_hooks;

/// Who runs a child. Queue means that nobody has taken it yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(kani, derive(kani::Arbitrary))]
pub(crate) enum Runner {
    Queue,
    Worker,
    Owner,
}

/// Decide a race for one child. The scope lock orders the attempts.
#[cfg_attr(kani, kani::requires(by != Runner::Queue))]
#[cfg_attr(kani, kani::ensures(|out: &Option<Runner>| match *out {
    Some(next) => now == Runner::Queue && !cancelled && next == by,
    None => now != Runner::Queue || cancelled,
}))]
pub(crate) fn take_child(now: Runner, cancelled: bool, by: Runner) -> Option<Runner> {
    (now == Runner::Queue && !cancelled).then_some(by)
}

/// What a child inherits at launch. The parent keeps an unbounded context.
pub(super) struct Place {
    bindings: Snapshot,
    deadline: Option<Deadline>,
    interruptible: bool,
    /// In a test, `bindings` has one more entry that tells where the child began.
    is_noted: bool,
}

/// A child that its parent has taken, and where it began.
pub(super) struct Claimed {
    pub(super) child: u64,
    pub(super) work: Compiled,
    pub(super) origin: Option<Arc<Origin>>,
}

impl Place {
    /// None inside a pool, whose slots belong to scheduled children.
    pub(super) fn here(origin: Option<&Arc<Origin>>) -> Option<Self> {
        super::pool::inherit_snapshot().is_none().then(|| {
            let mut bindings = Snapshot::capture();
            if let Some(origin) = origin.cloned() {
                bindings = bindings.noted(Note::start(origin));
            }
            Self {
                bindings,
                deadline: deadline::snapshot(),
                interruptible: waits::can_be_interrupted(),
                is_noted: origin.is_some(),
            }
        })
    }

    pub(super) fn origin(&self) -> Option<Arc<Origin>> {
        let note = self.is_noted.then(|| self.bindings.notes().next());
        note.flatten().map(|note| Arc::clone(&note.origin))
    }

    pub(super) fn is_current(&self) -> bool {
        let earlier = self.is_noted.then(|| self.bindings.before_note()).flatten();
        let parent = earlier.unwrap_or(&self.bindings);
        Self::here(None).is_some_and(|here| {
            parent.is(&here.bindings)
                && self.deadline == here.deadline
                && self.interruptible == here.interruptible
        })
    }
}

pub(crate) type ClosureEntry = unsafe extern "C" fn(*mut u8, *mut u8) -> u8;

/// A generated child that has not started. Dropping it releases its captures.
pub(crate) enum Compiled {
    /// `par let`, with a result or an error for the parent.
    Value {
        entry: RtChildEntryFn,
        pack: Pack,
        discard: Discard,
        propagates_err: bool,
    },
    /// `scope.spawn`, whose closure returns nothing.
    Closure { entry: ClosureEntry, env: Pack },
}

/// The words that generated code loads for its call, in argument order.
/// A closure reads only the first two, which hold its outcome and captures.
#[repr(C)]
pub(crate) struct Call {
    pub(crate) entry: *const (),
    pub(crate) first: *mut u8,
    pub(crate) second: *mut u8,
    pub(crate) child: u64,
    pub(crate) word: *mut usize,
}

#[repr(C, align(16))]
struct Header([u8; 32]);

/// Storage for one call. Its address stays fixed until the child returns.
#[repr(C)]
pub struct Frame<S> {
    pub(crate) call: Call,
    scope: S,
    word: usize,
    header: Header,
    discard: Option<Discard>,
    /// The drain's own mask was lifted for this child.
    pub(crate) remask: bool,
}

/// Fix the storage before taking the addresses that the child writes to.
pub(crate) fn open_frame<S>(work: Compiled, scope: S, child: u64) -> *mut Frame<S> {
    let (entry, captures, discard) = match work {
        Compiled::Value {
            entry,
            pack,
            discard,
            ..
        } => (entry as *const (), pack.take(), Some(discard)),
        Compiled::Closure { entry, env } => (entry as *const (), env.take(), None),
    };
    let frame = Box::into_raw(Box::new(Frame {
        call: Call {
            entry,
            first: captures,
            second: captures,
            child,
            word: std::ptr::null_mut(),
        },
        scope,
        word: 0,
        header: Header([0; 32]),
        discard,
        remask: false,
    }));
    // SAFETY: This function owns the new allocation. Every address stays
    // inside it and is used only before close_frame takes it back.
    // KANI: proof_claimed_call_frame
    unsafe {
        if discard.is_some() {
            (*frame).call.second = (&raw mut (*frame).scope).cast();
        } else {
            (*frame).call.first = (&raw mut (*frame).header).cast();
        }
        (*frame).call.word = &raw mut (*frame).word;
    }
    frame
}

/// # Safety
/// `frame` came from [`open_frame`], its call has returned and nothing else
/// uses it. Each frame may be closed once.
// KANI: proof_claimed_call_frame
pub(crate) unsafe fn close_frame<S>(frame: *mut Frame<S>) -> Closed<S> {
    // SAFETY: The caller returns the one allocation made by open_frame.
    // KANI: proof_claimed_call_frame
    let frame = unsafe { Box::from_raw(frame) };
    Closed {
        scope: frame.scope,
        child: frame.call.child,
        word: frame.word,
        discard: frame.discard,
        remask: frame.remask,
    }
}

pub(crate) struct Closed<S> {
    pub(crate) scope: S,
    pub(crate) child: u64,
    pub(crate) word: usize,
    pub(crate) discard: Option<Discard>,
    remask: bool,
}

/// A child gets its own scope handle, where a failing one leaves its error.
fn child_scope(owner: Arc<Scope>, child: u64, propagates_err: bool) -> RtScope {
    let mut scope = RtScope::from_arc(owner);
    scope.child_error = propagates_err.then(|| (child, Mutex::new(None)));
    scope
}

fn closure_outcome(status: u8) -> ChildOutcome {
    if status == CallStatus::Ok.as_u8() {
        ChildOutcome::Value(Payload::Empty)
    } else {
        ChildOutcome::Cancelled
    }
}

fn value_outcome(mut scope: RtScope, status: u8, word: usize, discard: Discard) -> ChildOutcome {
    let error = scope.child_error.take().and_then(|(_, slot)| {
        slot.into_inner()
            .unwrap_or_else(|poison| poison.into_inner())
    });
    finish_outcome(status, word, discard, error)
}

impl Compiled {
    /// A closure without arguments or a result.
    ///
    /// # Safety
    /// `entry` is a compiled `(outcome, captures) -> status` entry that takes
    /// over `captures` once it runs. The caller transfers one strong reference
    /// to these sendable captures, or passes null if there are none.
    // KANI: proof_par_result_ownership
    pub(crate) unsafe fn closure(entry: ClosureEntry, captures: *mut u8) -> Self {
        // SAFETY: An unstarted closure owns one strong reference or null.
        // KANI: proof_par_result_ownership
        unsafe extern "C" fn release(captures: *mut u8) {
            // SAFETY: The caller transferred one ARC claim or a null handle.
            // KANI: proof_par_result_ownership
            unsafe { crate::arc::header::rt_rc_dec(captures.cast()) };
        }
        // SAFETY: The caller transfers the captures, and the entry takes
        // responsibility for them once it runs.
        // KANI: proof_par_result_ownership
        let env = unsafe { Pack::new(captures, release) };
        Self::Closure { entry, env }
    }

    /// Run on the task that a worker started for this child.
    pub(super) fn run(self, child: &ChildContext) -> ChildOutcome {
        let id = child.child_id();
        match self {
            Self::Value {
                entry,
                pack,
                discard,
                propagates_err,
            } => {
                let mut scope = child_scope(Arc::clone(child.scope()), id, propagates_err);
                let mut word = 0;
                // SAFETY: This is the unique consuming call. The stack scope and
                // output word stay live throughout the synchronous child entry.
                // KANI: proof_par_result_ownership
                let status = unsafe { entry(pack.take(), &mut scope, id, &mut word) };
                value_outcome(scope, status, word, discard)
            }
            Self::Closure { entry, env } => {
                let mut header = Header([0; 32]);
                // SAFETY: A void closure needs no payload. The aligned header
                // lives through this unique invocation, which consumes the env.
                // KANI: proof_par_result_ownership
                let status = unsafe { entry(header.0.as_mut_ptr(), env.take()) };
                closure_outcome(status)
            }
        }
    }
}

/// One child taken by its parent and not yet finished.
pub type RtClaim = Frame<RtScope>;

fn open(scope: &Arc<Scope>, claimed: Option<Claimed>) -> *mut RtClaim {
    let Some(Claimed {
        child,
        work,
        origin,
    }) = claimed
    else {
        return std::ptr::null_mut();
    };
    let propagates_err = matches!(
        work,
        Compiled::Value {
            propagates_err: true,
            ..
        }
    );
    // A child on this stack is still a distinct logical task. It cannot
    // inherit permission to enter its parent's actor directly.
    inline_enter(origin);
    open_frame(
        work,
        child_scope(Arc::clone(scope), child, propagates_err),
        child,
    )
}

/// Take the next unstarted child while the parent waits for all of them.
/// Null means that every child has started, finished or been cancelled.
///
/// # Safety
/// A non-null scope is live and owned by the calling task, which has set the
/// cancellation mask once for this drain. The caller makes the returned call
/// once and then passes it to [`rt_claim_finish`].
// SAFETY: The generated drain borrows its scope for this call only.
// KANI: proof_scope_c_abi_handle_and_null_guards
#[runtime(names_caller)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_scope_claim_next(scope: *mut RtScope) -> *mut RtClaim {
    // SAFETY: The caller supplies a live scope or null.
    // KANI: proof_scope_c_abi_handle_and_null_guards
    let Some(scope) = (unsafe { scope.as_ref() }) else {
        return std::ptr::null_mut();
    };
    if !scope.scope.has_children() {
        return std::ptr::null_mut();
    }
    // The child must observe cancellation as it would on its own task. A
    // mask from an outer cleanup still applies and refuses the claim.
    scope.scope.close();
    let hooks = scheduler_hooks();
    hooks.set_cancel_masked(false);
    // The held child has no worker coming for it, so it goes first.
    let next = scope.scope.claim_held().or_else(|| scope.scope.claim(None));
    let claim = open(&scope.scope, next);
    // SAFETY: A non-null claim is the new frame that open allocated. Nothing
    // else refers to it before this function returns.
    // KANI: proof_claimed_call_frame
    match unsafe { claim.as_mut() } {
        Some(frame) => frame.remask = true,
        None => {
            hooks.set_cancel_masked(true);
        }
    }
    claim
}

/// Take the child that the parent is about to read. Null means that it has
/// started, so the read waits as usual.
///
/// # Safety
/// A non-null handle belongs to a live scope of the calling task. The caller
/// makes the returned call once and then passes it to [`rt_claim_finish`].
// SAFETY: The enclosing scope owns the handle for the whole call.
// KANI: proof_par_result_ownership
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_par_claim(task: *const RtOwnedParTask) -> *mut RtClaim {
    // SAFETY: The caller supplies a handle from its open scope or null.
    // KANI: proof_par_result_ownership
    let child = unsafe { task.as_ref() }.and_then(RtOwnedParTask::scheduled);
    child.map_or(std::ptr::null_mut(), |(scope, child)| {
        open(scope, scope.claim(Some(child.child_id)))
    })
}

/// Publish the result of a claimed child and restore the parent's actor turn.
///
/// # Safety
/// `claim` came from one of the claim functions, its call has returned
/// `status`, and it has not been finished before.
// SAFETY: The generated call gives back the frame that it received.
// KANI: proof_claimed_call_frame
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_claim_finish(claim: *mut RtClaim, status: u8) {
    // SAFETY: The caller returns the frame after its only call.
    // KANI: proof_claimed_call_frame
    let done = unsafe { close_frame(claim) };
    rt_actor_inline_exit();
    if done.remask {
        scheduler_hooks().set_cancel_masked(true);
    }
    let owner = Arc::clone(&done.scope.scope);
    let outcome = match done.discard {
        Some(discard) => value_outcome(done.scope, status, done.word, discard),
        None => closure_outcome(status),
    };
    owner.finish_child(done.child, outcome, None);
}

#[cfg(test)]
#[cfg(not(miri))]
mod tests {
    use super::*;
    use crate::sched::{Runtime, RuntimeConfig, TaskTerminal};
    use crate::scope::scope::rt_scope_spawn_closure_void;
    use crate::sync::bridge::Interruption;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    /// One worker cannot start a queued child while the parent holds it.
    fn on_one_worker(body: impl FnOnce() + Send + 'static) {
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let task = runtime.spawn(body).unwrap();
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
        // The queued entry of a claimed child must also finish quietly.
        runtime.wait_idle();
        runtime.shutdown();
    }

    fn drain(scope: &Arc<Scope>) {
        scope.drain();
        scope.end();
    }

    /// Stand in for the loop that generated code runs before a drain.
    fn run_waiting(scope: &mut RtScope, mut during: impl FnMut()) -> usize {
        let hooks = scheduler_hooks();
        hooks.set_cancel_masked(true);
        let mut count = 0;
        loop {
            // SAFETY: The scope is live and the mask above is this drain's.
            let claim = unsafe { rt_scope_claim_next(scope) };
            // SAFETY: A claim stays valid until the finish call below.
            let Some(frame) = (unsafe { claim.as_ref() }) else {
                break;
            };
            assert!(!hooks.is_cancel_masked(), "a child observes cancellation");
            during();
            // SAFETY: Every child here is a closure with this exact entry type.
            let status = unsafe {
                let entry = std::mem::transmute::<*const (), ClosureEntry>(frame.call.entry);
                entry(frame.call.first, frame.call.second)
            };
            // SAFETY: The call returned, and this is the claim's only finish.
            unsafe { rt_claim_finish(claim, status) };
            assert!(hooks.is_cancel_masked(), "the drain keeps its mask");
            count += 1;
        }
        hooks.set_cancel_masked(false);
        count
    }

    #[test]
    fn a_draining_owner_runs_unstarted_children_once_on_its_own_task() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        static TASK: AtomicU64 = AtomicU64::new(0);
        // SAFETY: The captureless test closure reads no pointers.
        unsafe extern "C" fn work(_: *mut u8, _: *mut u8) -> u8 {
            RUNS.fetch_add(1, Ordering::Relaxed);
            TASK.store(scheduler_hooks().current_task_id().0, Ordering::Relaxed);
            CallStatus::Ok.as_u8()
        }
        on_one_worker(|| {
            let mut scope = RtScope::from_arc(Scope::begin(None));
            for _ in 0..3 {
                // SAFETY: The live scope supervises a captureless closure.
                unsafe { rt_scope_spawn_closure_void(&raw mut scope, work, std::ptr::null_mut()) };
            }
            assert_eq!(run_waiting(&mut scope, || {}), 3);
            assert_eq!(
                TASK.load(Ordering::Relaxed),
                scheduler_hooks().current_task_id().0
            );
            assert_eq!(scope.scope.live_count(), 0);
            assert!(!scope.scope.is_admission_open(), "a drain admits nothing");
            drain(&scope.scope);
        });
        assert_eq!(RUNS.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn the_entry_of_a_claimed_child_never_meets_another_child() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        // SAFETY: The captureless test closure reads no pointers.
        unsafe extern "C" fn work(_: *mut u8, _: *mut u8) -> u8 {
            RUNS.fetch_add(1, Ordering::Relaxed);
            CallStatus::Ok.as_u8()
        }
        on_one_worker(|| {
            let mut scope = RtScope::from_arc(Scope::begin(None));
            let spawn = |scope: &mut RtScope| {
                // SAFETY: The live scope supervises a captureless closure.
                unsafe { rt_scope_spawn_closure_void(scope, work, std::ptr::null_mut()) }
            };
            // A worker runs the first child, and the second takes over its slot.
            spawn(&mut scope);
            while scope.scope.live_count() > 0 {
                crate::sched::worker::yield_current_task();
            }
            for _ in 0..4 {
                assert_eq!(spawn(&mut scope), CallStatus::Ok.as_u8());
            }
            assert_eq!(RUNS.load(Ordering::Relaxed), 1);

            // The owner takes two of the four, whose entries stay in the queue.
            let hooks = scheduler_hooks();
            for left in [3, 2] {
                hooks.set_cancel_masked(true);
                // SAFETY: The scope is live and the mask above is this drain's.
                let claim = unsafe { rt_scope_claim_next(&raw mut scope) };
                assert!(!claim.is_null());
                // SAFETY: The child is the closure above, and this is its only finish.
                unsafe { rt_claim_finish(claim, work(std::ptr::null_mut(), std::ptr::null_mut())) };
                hooks.set_cancel_masked(false);
                assert_eq!(scope.scope.live_count(), left);
                assert_eq!(
                    spawn(&mut scope),
                    CallStatus::Cancel.as_u8(),
                    "a drain admits nothing"
                );
            }
            // All four entries run now: two find their child, and two find nothing.
            drain(&scope.scope);
            assert_eq!(scope.scope.live_count(), 0);
        });
        assert_eq!(RUNS.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn cancelling_a_claimed_child_leaves_no_signal_on_its_owner() {
        // SAFETY: The captureless test closure reads no pointers.
        unsafe extern "C" fn stops(_: *mut u8, _: *mut u8) -> u8 {
            match scheduler_hooks().check_interruption() {
                Some(Interruption::Targeted(_)) => CallStatus::Cancel.as_u8(),
                _ => CallStatus::Ok.as_u8(),
            }
        }
        on_one_worker(|| {
            let mut scope = RtScope::from_arc(Scope::begin(None));
            for _ in 0..2 {
                // SAFETY: The live scope supervises a captureless closure.
                unsafe { rt_scope_spawn_closure_void(&raw mut scope, stops, std::ptr::null_mut()) };
            }
            let owner = Arc::clone(&scope.scope);
            let ran = run_waiting(&mut scope, || {
                owner.cancel();
                assert_eq!(
                    scheduler_hooks().check_interruption(),
                    Some(Interruption::Targeted(owner.id())),
                    "stop the child through its scope"
                );
            });
            assert_eq!(ran, 1, "a cancelled child never starts");
            drain(&scope.scope);
            assert_eq!(scheduler_hooks().check_interruption(), None);
        });
    }

    #[test]
    fn a_child_from_another_context_waits_for_a_worker() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        // SAFETY: The captureless test closure reads no pointers.
        unsafe extern "C" fn work(_: *mut u8, _: *mut u8) -> u8 {
            RUNS.fetch_add(1, Ordering::Relaxed);
            CallStatus::Ok.as_u8()
        }
        on_one_worker(|| {
            let mut scope = RtScope::from_arc(Scope::begin(None));
            let spawn = |scope: &mut RtScope| {
                // SAFETY: The live scope supervises a captureless closure.
                unsafe { rt_scope_spawn_closure_void(scope, work, std::ptr::null_mut()) };
            };
            let now = std::time::Instant::now();
            let limit = deadline::enter(now, 60_000, scope.scope.id());
            spawn(&mut scope);
            drop(limit);
            assert_eq!(run_waiting(&mut scope, || {}), 0, "a shorter deadline");
            drain(&scope.scope);
            assert_eq!(RUNS.load(Ordering::Relaxed), 1);

            let mut scope = RtScope::from_arc(Scope::begin(None));
            spawn(&mut scope);
            let hooks = scheduler_hooks();
            hooks.set_cancel_masked(true);
            assert_eq!(run_waiting(&mut scope, || {}), 0, "an outer cleanup");
            hooks.set_cancel_masked(false);
            drain(&scope.scope);
        });
        assert_eq!(RUNS.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_held_child_runs_at_the_drain_or_through_the_queue() {
        static RUNS: AtomicUsize = AtomicUsize::new(0);
        static TASK: AtomicU64 = AtomicU64::new(0);
        // SAFETY: The captureless test closure reads no pointers.
        unsafe extern "C" fn work(_: *mut u8, _: *mut u8) -> u8 {
            RUNS.fetch_add(1, Ordering::Relaxed);
            TASK.store(scheduler_hooks().current_task_id().0, Ordering::Relaxed);
            CallStatus::Ok.as_u8()
        }
        // Several workers look for work while the child is held.
        let runtime = Runtime::with_config(RuntimeConfig {
            worker_permits: 4,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let task = runtime
            .spawn(|| {
                let me = scheduler_hooks().current_task_id().0;
                let held = || {
                    let mut scope = RtScope::from_arc(Scope::begin(None));
                    scope.scope.hold_next();
                    // SAFETY: The live scope supervises a captureless closure.
                    unsafe {
                        rt_scope_spawn_closure_void(&raw mut scope, work, std::ptr::null_mut())
                    };
                    scope
                };
                let mut scope = held();
                std::thread::sleep(std::time::Duration::from_millis(20));
                assert_eq!(RUNS.load(Ordering::Relaxed), 0, "no worker may start it");
                assert_eq!(run_waiting(&mut scope, || {}), 1);
                assert_eq!(TASK.load(Ordering::Relaxed), me);
                drain(&scope.scope);

                // A drain without the claim loop still runs the child.
                drain(&held().scope);
                assert_eq!(RUNS.load(Ordering::Relaxed), 2);
                assert_ne!(TASK.load(Ordering::Relaxed), me);

                // A cancelled one finishes without its body.
                let mut scope = held();
                scope.scope.cancel();
                assert_eq!(run_waiting(&mut scope, || {}), 0);
                drain(&scope.scope);
                assert_eq!(RUNS.load(Ordering::Relaxed), 2);

                // Cleanup hands its child to a worker from the start.
                let hooks = scheduler_hooks();
                hooks.set_cancel_masked(true);
                let scope = held();
                assert!(scope.scope.claim_held().is_none());
                hooks.set_cancel_masked(false);
                drain(&scope.scope);
                assert_eq!(RUNS.load(Ordering::Relaxed), 3);
            })
            .unwrap();
        assert_eq!(task.join_blocking(), TaskTerminal::Completed);
        runtime.shutdown();
    }
}
