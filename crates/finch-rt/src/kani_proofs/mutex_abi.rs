//! The C entries for mutexes, with real locks behind the pointers. The caller
//! is one task that never has to wait.

#[cfg(all(feature = "kani-check", not(kani)))]
use super::kani;
#[cfg(kani)]
use crate::sched::park::WaitPolicy;
#[cfg(kani)]
use crate::sync::bridge::*;
#[cfg(kani)]
use crate::sync::mutex::{MultiMutexGuard, MutexError, RawMutexCore};
use crate::sync::mutex::{
    RtMutex, collect_mutex_cores, rt_mutex_destroy, rt_mutex_init, rt_mutex_lock,
    rt_mutex_lock_multi, rt_mutex_unlock, rt_mutex_unlock_multi,
};
use core::mem::MaybeUninit;
use finch_abi::CallStatus;

/// One running task without a cancellation.
#[cfg(kani)]
struct OneTask;

#[cfg(kani)]
impl SchedulerHooks for OneTask {
    fn current_task_id(&self) -> TaskId {
        TaskId(7)
    }
    fn check_interruption(&self) -> Option<Interruption> {
        None
    }
    fn set_cancel_masked(&self, _: bool) -> bool {
        false
    }
    fn now_ns(&self) -> u64 {
        0
    }
    fn spawn_child_task(&self, _: Box<dyn FnOnce(TaskId) + Send + 'static>) -> TaskId {
        unreachable!("no child")
    }
    fn create_waiter(&self) -> WaiterHandle {
        unreachable!("no wait")
    }
    fn park_with_policy(&self, _: &WaiterHandle, _: WaitPolicy) -> WaitResult {
        unreachable!("no wait")
    }
    fn wake_waiter(&self, _: &WaiterHandle) -> bool {
        unreachable!("no wait")
    }
    fn retire_waiter(&self, _: &WaiterHandle) {
        unreachable!("no wait")
    }
    fn outer_interruption(&self, _: ScopeId) -> Option<Interruption> {
        None
    }
    fn consume_targeted_interrupt(&self, _: ScopeId) -> bool {
        false
    }
    fn is_cancel_masked(&self) -> bool {
        false
    }
    fn notify_task_interrupted(&self, _: TaskId, _: Interruption) {
        unreachable!("no other task")
    }
    fn schedule_timer(&self, _: u64, _: Box<dyn FnOnce() + Send + 'static>) -> TimerHandle {
        unreachable!("no timer")
    }
    fn cancel_timer(&self, _: TimerHandle) {
        unreachable!("no timer")
    }
}

#[cfg(kani)]
fn one_task() -> &'static dyn SchedulerHooks {
    &OneTask
}

// One task never waits and makes no mistake that traps. Each of these is a
// counterexample when it is reached, before it formats a report.
#[cfg(kani)]
fn unexpected_wait(_: TaskId, _: Option<TaskId>) {
    panic!("one task never waits for a lock")
}
#[cfg(kani)]
fn unexpected_end(_: TaskId) {
    panic!("one task never ends a wait")
}
#[cfg(kani)]
fn unexpected_record() -> &'static std::sync::Arc<crate::sync::diagnostics::LockDiagnostics> {
    panic!("one task never records a wait")
}
#[cfg(kani)]
fn unexpected_trap(_: &crate::sync::mutex::MutexError) -> ! {
    panic!("a valid call never traps")
}

/// Take the locks in array order. The real function has no unsafe code.
/// Its tests cover order, duplicates and cleanup.
#[cfg(kani)]
fn acquire<'a>(
    cores: &[&'a RawMutexCore],
    site: &'static str,
) -> Result<MultiMutexGuard<'a>, MutexError> {
    for core in cores {
        assert!(core.lock_at(site).is_ok());
    }
    Ok(MultiMutexGuard::holding(cores))
}

// The other outcome of acquisition leaves no lock held. Giving each
// outcome a proof keeps the two possible owner states separate.
#[cfg(kani)]
fn cancel<'a>(_: &[&'a RawMutexCore], _: &'static str) -> Result<MultiMutexGuard<'a>, MutexError> {
    Err(MutexError::Interrupted(Interruption::Cancelled))
}

/// Room for as many mutexes, as in the objects of a program. No lock is made.
fn objects<const N: usize>() -> [MaybeUninit<RtMutex>; N] {
    [const { MaybeUninit::uninit() }; N]
}

static SITE: &str = "a:1";

fn keeps_site(lock: *mut RtMutex) -> bool {
    // SAFETY: Every caller still owns this lock.
    let site = unsafe { (*lock).held_at() };
    site.is_some_and(|site| core::ptr::eq(site, SITE))
}

fn held(lock: *mut RtMutex) -> bool {
    // SAFETY: Every caller still owns this lock.
    unsafe { (*lock).owner() }.is_some()
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::sync::bridge::scheduler_hooks, one_task))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::waits::check_mutex_wait, unexpected_wait)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::waits::wait_is_over, unexpected_end)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::diagnostics::global_lock_diagnostics, unexpected_record)
)]
#[cfg_attr(kani, kani::stub(crate::trap::mutex, unexpected_trap))]
pub(super) fn proof_mutex_c_abi_single() {
    let mut objects = objects::<2>();
    let [lock, other] = objects.each_mut().map(MaybeUninit::as_mut_ptr);
    // SAFETY: Each lock is made in room of its own, used while it lives and
    // ended once.
    unsafe {
        rt_mutex_init(lock);
        rt_mutex_init(other);
        assert!(rt_mutex_lock(lock, SITE.as_ptr(), SITE.len()) == CallStatus::Ok.as_u8());
        assert!(held(lock) && !held(other), "take the lock that was named");
        assert!(keeps_site(lock), "keep the line of the call");
        rt_mutex_unlock(lock);
        assert!(!held(lock), "release the lock that was named");
        rt_mutex_destroy(lock);
        assert!(!held(other), "the other lock is still alive");
        rt_mutex_destroy(other);
    }
    #[cfg(kani)]
    kani::cover!(true, "lock, unlock and destroy");
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(3))]
#[cfg_attr(kani, kani::stub(crate::sync::bridge::scheduler_hooks, one_task))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::waits::check_mutex_wait, unexpected_wait)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::waits::wait_is_over, unexpected_end)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::diagnostics::global_lock_diagnostics, unexpected_record)
)]
#[cfg_attr(kani, kani::stub(crate::trap::mutex, unexpected_trap))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::multi_lock::acquire_multi_cores, acquire)
)]
pub(super) fn proof_mutex_c_abi_multi() {
    check_multi(CallStatus::Ok);
    #[cfg(kani)]
    kani::cover!(true, "both locks were taken and released");
}

#[cfg(kani)]
#[kani::proof]
#[kani::unwind(3)]
#[kani::stub(crate::sync::bridge::scheduler_hooks, one_task)]
#[kani::stub(crate::trap::mutex, unexpected_trap)]
#[kani::stub(crate::sync::multi_lock::acquire_multi_cores, cancel)]
pub(super) fn proof_mutex_c_abi_multi_cancel() {
    check_multi(CallStatus::Cancel);
    kani::cover!(true, "a cancelled call");
}

fn check_multi(expected: CallStatus) {
    // Keep the three locks in distinct allocations. Only the two pointers
    // passed across the ABI need to be contiguous.
    let [mut a, mut b, mut c] = objects::<3>();
    let (first, second, other) = (a.as_mut_ptr(), b.as_mut_ptr(), c.as_mut_ptr());
    let pair = [second, first];
    // SAFETY: The array and its locks outlive every call. Each lock is made
    // and ended once.
    unsafe {
        rt_mutex_init(first);
        rt_mutex_init(second);
        rt_mutex_init(other);
        let status = rt_mutex_lock_multi(pair.as_ptr(), 2, SITE.as_ptr(), SITE.len());
        assert!(status == expected.as_u8(), "return the acquisition status");
        if expected == CallStatus::Ok {
            assert!(
                held(first) && held(second) && !held(other),
                "take exactly the locks in the array"
            );
            assert!(
                keeps_site(first) && keeps_site(second),
                "keep the line of the call"
            );
            rt_mutex_unlock_multi(pair.as_ptr(), 2);
        }
        assert!(
            !held(first) && !held(second) && !held(other),
            "the caller owes no unlock"
        );
        rt_mutex_destroy(first);
        rt_mutex_destroy(second);
        rt_mutex_destroy(other);
    }
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(4))]
#[cfg_attr(kani, kani::stub(crate::sync::bridge::scheduler_hooks, one_task))]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::waits::check_mutex_wait, unexpected_wait)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::actor::waits::wait_is_over, unexpected_end)
)]
#[cfg_attr(
    kani,
    kani::stub(crate::sync::diagnostics::global_lock_diagnostics, unexpected_record)
)]
#[cfg_attr(kani, kani::stub(crate::trap::mutex, unexpected_trap))]
pub(super) fn proof_mutex_c_abi_multi_refusals() {
    let mut objects = objects::<1>();
    let lock = objects[0].as_mut_ptr();
    let gap = [lock, core::ptr::null_mut()];
    let count: usize = kani::any();
    // SAFETY: Bad counts and the null array are refused before a read. The
    // array holds two pointers, and its first one is live.
    unsafe {
        rt_mutex_init(lock);
        if !(2..=10).contains(&count) {
            assert!(collect_mutex_cores(gap.as_ptr(), count).is_none());
        }
        assert!(collect_mutex_cores(core::ptr::null(), 2).is_none());
        assert!(
            collect_mutex_cores(gap.as_ptr(), 2).is_none(),
            "a null element is refused"
        );
        rt_mutex_destroy(lock);
    }
    #[cfg(kani)]
    kani::cover!(count > 10, "more locks than the array holds");
}

#[cfg(all(feature = "kani-check", not(kani)))]
pub(super) fn run_smoke_proofs() {
    crate::sync::run_in_fresh_task(|_| {
        proof_mutex_c_abi_single();
        proof_mutex_c_abi_multi();
        proof_mutex_c_abi_multi_refusals();
    });
}
