//! Native actor turns. A request lives on the caller's green stack, including
//! its arguments, result slot and cleanup. The mailbox grants the caller the
//! right to run that stack frame. No separate worker or pool slot is needed.
//!
//! Independent actors synchronize on separate owner shards. A contended
//! actor also uses the wait-graph lock to publish its payload to the next
//! owner. No user code, parking or waking runs under a metadata lock.

use std::collections::{VecDeque, hash_map::Entry};
use std::sync::Arc;

use finch_abi::ObjHeader;

use crate::arc::actors::roots;
use crate::scope::origins::{self, Origin};

use super::bridge::{SchedulerHooks, TaskId, WaiterHandle, scheduler_hooks};
use super::service::DEFAULT_MAILBOX_CAPACITY;

pub(crate) mod registry;
pub(crate) mod waits;

#[cfg(all(feature = "kani-check", not(kani)))]
pub(crate) use registry::hold_turn;
#[cfg(test)]
pub(crate) use registry::is_idle;
use registry::{Owner, frames, mailboxes, owners};
pub(crate) use registry::{forget_note, note_if_idle};

type ActorId = usize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) waiter: WaiterHandle,
    pub(crate) site: &'static str,
}

/// One decision for both interleavings of dispatch and cancellation. The
/// generation distinguishes any earlier registration on the same task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Resume {
    Run,
    Withdraw,
    Retry,
}

pub(crate) fn resume_decision(
    owner: WaiterHandle,
    waiter: WaiterHandle,
    interrupted: bool,
) -> Resume {
    if owner == waiter {
        Resume::Run
    } else if interrupted {
        Resume::Withdraw
    } else {
        Resume::Retry
    }
}

/// Only admitted requests count against the bound. A free place is assigned
/// under the same lock that removed the previous occupant, even if that
/// occupant was cancelled. Pending callers need no separate wake for admission.
pub(crate) struct Mailbox {
    owner: Request,
    admitted: VecDeque<Request>,
    waiting: VecDeque<Request>,
}

impl Mailbox {
    pub(crate) fn new(owner: Request) -> Self {
        Self {
            owner,
            admitted: VecDeque::new(),
            waiting: VecDeque::new(),
        }
    }

    pub(crate) fn submit(&mut self, request: Request, capacity: usize) {
        if self.admitted.len() < capacity {
            self.admitted.push_back(request);
        } else {
            self.waiting.push_back(request);
        }
    }

    fn fill_slot(&mut self) {
        if let Some(next) = self.waiting.pop_front() {
            self.admitted.push_back(next);
        }
    }

    pub(crate) fn withdraw(&mut self, waiter: WaiterHandle) -> bool {
        if let Some(i) = self.admitted.iter().position(|r| r.waiter == waiter) {
            self.admitted.remove(i);
            self.fill_slot();
            true
        } else if let Some(i) = self.waiting.iter().position(|r| r.waiter == waiter) {
            self.waiting.remove(i);
            true
        } else {
            false
        }
    }

    pub(crate) fn dispatch(&mut self) -> Option<Request> {
        let next = self.admitted.pop_front()?;
        self.fill_slot();
        self.owner = next;
        Some(next)
    }
}

/// Read compiler-emitted, process-lifetime diagnostic text.
///
/// # Safety
/// A non-null site must address len bytes in immutable static storage.
// SAFETY: The generated object file owns the site bytes until process exit.
// KANI: proof_actor_static_site_and_mailbox
pub(crate) unsafe fn static_site(site: *const u8, len: usize) -> &'static str {
    if site.is_null() || len == 0 {
        return "<actor method>";
    }
    // SAFETY: The caller supplies len readable static bytes.
    // KANI: proof_actor_static_site_and_mailbox
    let bytes = unsafe { core::slice::from_raw_parts(site, len) };
    core::str::from_utf8(bytes).unwrap_or("<actor method>")
}

/// Request a turn. A committed dispatch wins a race with cancellation. The
/// callee arms turn cleanup before checking cancellation again. A zero result
/// means withdrawal won, so the callee skips the body and owes no exit.
///
/// # Safety
/// The caller holds a strong reference to actor from before entry through
/// the matching exit. site is null or points to site_len static bytes.
// SAFETY: The method activation retains its receiver and the site is static.
// KANI: proof_actor_static_site_and_mailbox
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_actor_enter(
    actor: *mut ObjHeader,
    site: *const u8,
    site_len: usize,
) -> u8 {
    if actor.is_null() {
        crate::trap::actor_invariant("null receiver");
    }
    let hooks = scheduler_hooks();
    if hooks.check_interruption().is_some() {
        return 0;
    }
    let task = hooks.current_task_id();
    let actor_id = actor.addr();
    {
        let mut task_frames = frames(task);
        if task_frames.current(task) == Some(actor_id) {
            task_frames.push(task, Some(actor_id));
            return 1;
        }
    }
    // SAFETY: The generated activation keeps this initialized receiver live.
    // KANI: proof_actor_graph_lifetime
    unsafe {
        if roots::can_close_cycle((*actor).desc()) && !roots::enter(actor) {
            crate::arc::actors::roots::owe();
            crate::sched::worker::pay_now();
        }
    }
    // SAFETY: The compiler supplies static diagnostic text as documented above.
    // KANI: proof_actor_static_site_and_mailbox
    let site = unsafe { static_site(site, site_len) };
    u8::from(enter(actor_id, task, site, hooks))
}

fn enter(actor: ActorId, task: TaskId, site: &'static str, hooks: &dyn SchedulerHooks) -> bool {
    let mut waiter = {
        let mut active = owners(actor);
        if hooks.check_interruption().is_some() {
            return false;
        }
        let slot = match active.entry(actor) {
            Entry::Occupied(e) if !matches!(e.get(), Owner::Noted) => e.into_mut(),
            free => {
                let noted = matches!(free, Entry::Occupied(_));
                free.insert_entry(Owner::Immediate(Request {
                    waiter: WaiterHandle {
                        task_id: task,
                        generation: 0,
                    },
                    site,
                }));
                frames(task).push(task, Some(actor));
                drop(active);
                // The search must know before the method changes a field.
                if noted {
                    crate::arc::actors::report_note(actor);
                }
                return true;
            }
        };

        // The owner cannot leave during promotion. Once queued, every change
        // of owner for this actor is serialized by its mailbox shard lock.
        let mut queued = mailboxes(actor);
        if let Some(owner) = slot.begin_queue() {
            queued.insert(actor, Mailbox::new(owner));
        }
        drop(active);
        let Some(mailbox) = queued.get_mut(&actor) else {
            crate::trap::actor_invariant("missing actor mailbox");
        };
        let waiter = hooks.create_waiter();
        let request = Request { waiter, site };
        mailbox.submit(request, DEFAULT_MAILBOX_CAPACITY);
        let owner = mailbox.owner.waiter.task_id;
        let added = waits::insert_request_entry(task, actor, request);
        drop(queued);
        if added {
            waits::note_actor_wait_added();
        }
        crate::arc::actors::hurry(owner);
        waits::check_actor_wait_cycle(task).print();
        waiter
    };

    loop {
        let _ = hooks.park_waiter(&waiter, true);
        hooks.retire_waiter(&waiter);
        let mut queued = mailboxes(actor);
        let Some(mailbox) = queued.get_mut(&actor) else {
            crate::trap::actor_invariant("lost actor request");
        };
        match resume_decision(
            mailbox.owner.waiter,
            waiter,
            hooks.check_interruption().is_some(),
        ) {
            Resume::Run => {
                drop(queued);
                frames(task).push(task, Some(actor));
                return true;
            }
            Resume::Withdraw => {
                if !mailbox.withdraw(waiter) {
                    crate::trap::actor_invariant("lost cancelled request");
                }
                let removed = waits::remove_request_entry(task);
                drop(queued);
                if removed {
                    waits::finish_removed_request(task);
                }
                return false;
            }
            Resume::Retry => {}
        }
        // A spurious wake must preserve the request's FIFO position.
        let Some(request) = mailbox
            .admitted
            .iter_mut()
            .chain(&mut mailbox.waiting)
            .find(|r| r.waiter == waiter)
        else {
            crate::trap::actor_invariant("lost parked request");
        };
        waiter = hooks.create_waiter();
        request.waiter = waiter;
        let refreshed = *request;
        let added = waits::insert_request_entry(task, actor, refreshed);
        drop(queued);
        if added {
            waits::note_actor_wait_added();
        }
        waits::check_actor_wait_cycle(task).print();
    }
}

/// Whether another task waits for a turn of an actor that `task` has.
pub(crate) fn is_waited_for(task: TaskId) -> bool {
    let turns_of_task = frames(task).all(task);
    if turns_of_task.is_empty() {
        return false;
    }
    turns_of_task.into_iter().any(|actor| {
        mailboxes(actor).get(&actor).is_some_and(|mailbox| {
            mailbox.owner.waiter.task_id == task
                && !(mailbox.admitted.is_empty() && mailbox.waiting.is_empty())
        })
    })
}

/// End a successful entry after all user cleanup and structured drains. A
/// nested direct call gives control back to its caller in the same turn.
/// The receiver is borrowed, exactly as in rt_actor_enter.
#[unsafe(no_mangle)]
pub extern "C" fn rt_actor_exit(actor: *mut ObjHeader) {
    let hooks = scheduler_hooks();
    let task = hooks.current_task_id();
    let actor = actor.addr();
    if frames(task).pop(task, Some(actor)) == Some(actor) {
        return;
    }
    // The next owner may execute on a different worker. A buffered local
    // cycle candidate must never remain in the previous worker's list.
    // SAFETY: This task still has sole access to the entire private graph.
    // KANI: proof_arc_cycle_collector_transitions_and_traversability
    unsafe { crate::arc::flush_suspects_current() };
    let (next, removed_req) = {
        let mut active = owners(actor);
        let Entry::Occupied(slot) = active.entry(actor) else {
            crate::trap::actor_invariant("exit of idle actor");
        };
        if let Owner::Immediate(owner) = slot.get() {
            if owner.waiter.task_id != task {
                crate::trap::actor_invariant("exit by a different task");
            }
            slot.remove();
            return;
        }
        let mut queued = mailboxes(actor);
        let Some(mailbox) = queued.get_mut(&actor) else {
            crate::trap::actor_invariant("missing actor mailbox");
        };
        if mailbox.owner.waiter.task_id != task {
            crate::trap::actor_invariant("exit by a different task");
        }
        let next = mailbox.dispatch();
        let removed_req = if let Some(dispatched) = next {
            waits::remove_request_entry(dispatched.waiter.task_id)
        } else {
            queued.remove(&actor);
            slot.remove();
            false
        };
        (next, removed_req)
    };
    if let Some(next) = next {
        if removed_req {
            waits::finish_removed_request(next.waiter.task_id);
        }
        hooks.wake_waiter(&next.waiter);
    }
}

/// Suspend the parent's current actor permission for a same-stack child.
#[unsafe(no_mangle)]
pub extern "C" fn rt_actor_inline_enter() {
    inline_enter(None);
}

/// The same for a child that began somewhere else.
pub(crate) fn inline_enter(origin: Option<Arc<Origin>>) {
    let task = scheduler_hooks().current_task_id();
    frames(task).push(task, None);
    crate::scope::nesting::enter_inline();
    origins::enter_inline(origin);
}

/// Restore the parent's turn only after the inline child finishes cleanup.
#[unsafe(no_mangle)]
pub extern "C" fn rt_actor_inline_exit() {
    let task = scheduler_hooks().current_task_id();
    frames(task).pop(task, None);
    crate::scope::nesting::exit_inline();
    origins::leave_inline();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::rt_handle::OwnedHandle;
    use crate::arc::{rt_alloc_obj, rt_rc_dec};
    use crate::sync::{Interruption, run_in_fresh_task};
    use finch_abi::{OBJ_HEADER_SIZE, TypeDesc, TypeFlags};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FLIGHT: TypeDesc = TypeDesc {
        type_id: 0xAC10_0001,
        size: OBJ_HEADER_SIZE + 8,
        align: 8,
        payload_offset: OBJ_HEADER_SIZE,
        flags: TypeFlags::IS_ACTOR.union(TypeFlags::SHAREABLE),
        drop_hook: None,
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    fn flight() -> OwnedHandle {
        // SAFETY: Static descriptor with one aligned, initially unshared word.
        unsafe {
            let ptr = rt_alloc_obj(&FLIGHT);
            assert!((*ptr).is_shared(Ordering::Acquire));
            ptr.cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<usize>()
                .write(1);
            let claim = OwnedHandle::retain(ptr).unwrap();
            rt_rc_dec(ptr);
            claim
        }
    }

    fn request(obj: &OwnedHandle, site: &'static str) -> bool {
        // SAFETY: The test keeps obj alive until exit. site is static.
        unsafe { rt_actor_enter(obj.as_ptr(), site.as_ptr(), site.len()) != 0 }
    }

    fn reserve(obj: &OwnedHandle, pause: impl FnOnce()) -> bool {
        assert!(request(obj, "Flight.reserve at flight.finch:4:5"));
        assert!(request(obj, "Flight.available at flight.finch:9:5"));
        // SAFETY: The current task owns the only turn for this live actor.
        let seats = unsafe {
            obj.as_ptr()
                .cast::<u8>()
                .add(OBJ_HEADER_SIZE)
                .cast::<usize>()
        };
        // SAFETY: The test descriptor supplies one initialized word.
        let sold = unsafe { seats.read() } != 0;
        rt_actor_exit(obj.as_ptr());
        pause();
        if sold {
            // SAFETY: The outer turn remains exclusive across nested exit and suspension.
            unsafe { seats.write(0) };
        }
        rt_actor_exit(obj.as_ptr());
        sold
    }

    #[test]
    fn two_tasks_book_one_seat() {
        let obj = flight();
        let sales = Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let obj = obj.clone();
                let sales = Arc::clone(&sales);
                std::thread::spawn(move || {
                    run_in_fresh_task(|_| {
                        if reserve(&obj, std::thread::yield_now) {
                            sales.fetch_add(1, Ordering::Relaxed);
                        }
                    })
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(sales.load(Ordering::Relaxed), 1);
        assert!(!reserve(&obj, || {}));
        assert!(is_idle(obj.as_ptr().addr()));
    }

    #[test]
    fn queue_bound_and_cancellation_preserve_fifo() {
        let req = |i| Request {
            waiter: WaiterHandle {
                task_id: TaskId(i),
                generation: 1,
            },
            site: "reserve",
        };
        let mut mailbox = Mailbox::new(req(0));
        for n in 1..=67 {
            mailbox.submit(req(n), DEFAULT_MAILBOX_CAPACITY);
        }
        assert_eq!(mailbox.admitted.len(), 64);
        assert_eq!(mailbox.waiting.len(), 3);
        assert!(mailbox.withdraw(req(65).waiter));
        assert!(mailbox.withdraw(req(7).waiter));
        assert_eq!(mailbox.admitted.back(), Some(&req(66)));
        mailbox.submit(req(68), DEFAULT_MAILBOX_CAPACITY);
        for n in 1..=68 {
            if n != 7 && n != 65 {
                assert_eq!(mailbox.dispatch(), Some(req(n)));
                assert!(!mailbox.withdraw(req(n).waiter));
            }
        }
        assert_eq!(mailbox.dispatch(), None);
    }

    #[test]
    fn nested_turns_and_inline_masks_keep_both_actors_live() {
        let outer = flight();
        let inner = flight();
        let a = outer.as_ptr().addr();
        let b = inner.as_ptr().addr();
        let task = scheduler_hooks().current_task_id();
        assert!(request(&outer, "outer"));
        assert!(request(&outer, "reenter"));
        rt_actor_exit(outer.as_ptr());
        rt_actor_inline_enter();
        assert_eq!(frames(task).current(task), None);
        assert!(request(&inner, "inline child"));
        assert!(!is_idle(a) && !is_idle(b));
        rt_actor_exit(inner.as_ptr());
        assert_eq!(frames(task).current(task), None);
        rt_actor_inline_exit();
        assert_eq!(frames(task).current(task), Some(a));
        assert!(!is_idle(a) && is_idle(b));
        rt_actor_exit(outer.as_ptr());
        assert!(is_idle(a) && is_idle(b));
    }

    fn await_request(id: ActorId, position: usize, old: Option<WaiterHandle>) -> WaiterHandle {
        for _ in 0..100_000 {
            if let Some(request) = mailboxes(id)
                .get(&id)
                .and_then(|m| m.admitted.get(position))
                && Some(request.waiter) != old
            {
                return request.waiter;
            }
            std::thread::yield_now();
        }
        panic!("no new actor request at position {position}")
    }

    #[test]
    fn spurious_wake_preserves_fifo_and_handoff_never_looks_idle() {
        let obj = flight();
        let id = obj.as_ptr().addr();
        assert!(request(&obj, "first owner"));
        let (send, receive) = std::sync::mpsc::channel();
        let mut workers = Vec::new();
        for position in 0..3 {
            let child = obj.clone();
            let completed = send.clone();
            workers.push(std::thread::spawn(move || {
                run_in_fresh_task(|_| {
                    assert!(request(&child, "queued"));
                    assert!(!is_idle(id));
                    completed.send(position).unwrap();
                    rt_actor_exit(child.as_ptr());
                })
            }));
            await_request(id, position, None);
        }
        let old = await_request(id, 0, None);
        assert!(scheduler_hooks().wake_waiter(&old));
        let renewed = await_request(id, 0, Some(old));
        assert_eq!(renewed.task_id, old.task_id);
        assert!(!scheduler_hooks().wake_waiter(&old));
        assert!(!is_idle(id));
        rt_actor_exit(obj.as_ptr());
        for worker in workers {
            worker.join().unwrap();
        }
        drop(send);
        assert_eq!(receive.into_iter().collect::<Vec<_>>(), [0, 1, 2]);
        assert!(!mailboxes(id).contains_key(&id));
        assert!(is_idle(id));
    }

    #[test]
    fn an_error_after_registration_withdraws_a_cyclic_actor_request() {
        use crate::scope::{Scope, ScopeExitOutcome};
        run_in_fresh_task(|_| {
            let a = flight();
            let b = flight();
            let id = a.as_ptr().addr();
            let scope = Scope::begin(None);
            let owner = scheduler_hooks().current_task_id();
            assert!(request(&a, "a"));
            assert!(request(&b, "b"));
            scope
                .spawn_par_let_fallible(move |_| {
                    // Synchronize on registration, with no timer or wall clock.
                    assert_eq!(await_request(id, 0, None).task_id, owner);
                    Err::<(), _>("withdraw")
                })
                .unwrap();
            assert!(!request(&a, "a again"));
            rt_actor_exit(b.as_ptr());
            rt_actor_exit(a.as_ptr());
            assert!(matches!(scope.drain(), ScopeExitOutcome::Error(_)));
            scope.end();
            assert!(request(&a, "next caller"));
            rt_actor_exit(a.as_ptr());
            assert!(is_idle(id) && is_idle(b.as_ptr().addr()));
        })
    }

    #[test]
    fn cancelled_waiter_withdraws_before_entering_and_preserves_owner() {
        let obj = flight();
        assert!(request(&obj, "Flight.reserve"));
        let child = obj.clone();
        let worker = std::thread::spawn(move || {
            run_in_fresh_task(|_| {
                assert!(!request(&child, "Flight.other"));
            })
        });
        let id = obj.as_ptr().addr();
        let waiter = await_request(id, 0, None);
        scheduler_hooks().notify_task_interrupted(waiter.task_id, Interruption::Cancelled);
        worker.join().unwrap();
        assert!(mailboxes(id)[&id].admitted.is_empty());
        assert!(!is_idle(id));
        rt_actor_exit(obj.as_ptr());
        assert!(reserve(&obj, || {}));
    }

    #[cfg(not(miri))]
    #[test]
    fn timer_can_break_a_wait_cycle_without_a_trap() {
        use crate::scope::{BodyOutcome, TimeoutError, WithTimeoutOutcome, with_timeout};
        use crate::sync::ScopeId;
        let obj = flight();
        run_in_fresh_task(|_| {
            assert!(request(&obj, "Flight.outer"));
            rt_actor_inline_enter();
            let result: WithTimeoutOutcome<(), ()> = with_timeout(10, None, |_| {
                assert!(!request(&obj, "Flight.child"));
                BodyOutcome::Interrupted(Interruption::Targeted(ScopeId(0)))
            });
            assert_eq!(
                result,
                WithTimeoutOutcome::Result(Err(TimeoutError::Expired))
            );
            rt_actor_inline_exit();
            assert!(reserve(&obj, || {}));
            rt_actor_exit(obj.as_ptr());
        });
    }

    #[cfg(not(miri))]
    #[test]
    fn confirmed_deadlocks_trap_and_report_the_call_chain() {
        use crate::batteries_sys::process_rt::tests::{run_program, this_program};
        use crate::scope::Scope;

        const CASE: &str = "FINCH_TEST_ACTOR_CYCLE";
        if let Ok(case) = std::env::var(CASE) {
            let obj = flight();
            assert!(request(&obj, "Flight.outer at flight.finch:11:3"));
            let child = obj.clone();
            let call_child = move || {
                let _ = request(&child, "Flight.child at flight.finch:17:7");
            };
            if case == "inline" {
                rt_actor_inline_enter();
                call_child();
            } else if case == "mutex" {
                let lock = crate::sync::Mutex::new(());
                let other = lock.clone();
                let (tx, rx) = std::sync::mpsc::channel();
                let _thread = std::thread::spawn(move || {
                    let _grant = other.lock_at("grant").unwrap();
                    tx.send(()).unwrap();
                    call_child();
                });
                rx.recv().unwrap();
                let _grant = lock.lock_at("contended").unwrap();
            } else {
                let scope = Scope::begin(None);
                let child = scope.spawn(move |_| call_child()).unwrap();
                if case == "join" {
                    let _ = scope.join(child);
                }
                let _ = scope.drain();
            }
            panic!("deadlocked call must not return");
        }
        for case in ["join", "drain", "inline", "mutex"] {
            let name = "sync::actor::tests::confirmed_deadlocks_trap_and_report_the_call_chain";
            let args = ["--exact", name, "--nocapture"];
            let ended = run_program(&this_program(), &args, &[(CASE, case)], b"");
            let err = ended.err;
            assert!(!ended.success, "{case} unexpectedly succeeded");
            for text in [
                "trap: deadlock",
                "task ",
                "Flight.outer at flight.finch:11:3",
                "Flight.child at flight.finch:17:7",
            ] {
                assert!(err.contains(text), "{case}: missing {text}: {err}");
            }
            if case != "inline" {
                assert!(err.contains(case), "{case}: {err}");
            }
        }
    }

    #[test]
    fn contended_actors_across_shards_and_reentrant_turns_stay_isolated() {
        let actors: Vec<_> = (0..8).map(|_| flight()).collect();
        // Verify we span multiple distinct mailbox shards.
        let distinct_shards: std::collections::BTreeSet<_> = actors
            .iter()
            .map(|a| crate::sharded::shard_of(a.as_ptr().addr() as u64, crate::sharded::SHARDS))
            .collect();
        assert!(distinct_shards.len() >= 2);

        std::thread::scope(|s| {
            for actor in &actors {
                for _ in 0..3 {
                    let obj = actor.clone();
                    s.spawn(move || {
                        run_in_fresh_task(|_| {
                            for _ in 0..8 {
                                assert!(request(&obj, "outer"));
                                assert!(request(&obj, "inner_reentrant"));
                                rt_actor_exit(obj.as_ptr());
                                std::thread::yield_now();
                                rt_actor_exit(obj.as_ptr());
                            }
                        });
                    });
                }
            }
        });

        for actor in &actors {
            let id = actor.as_ptr().addr();
            assert!(!mailboxes(id).contains_key(&id));
            assert!(is_idle(id));
        }
    }
}
