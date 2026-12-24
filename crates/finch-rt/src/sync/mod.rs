//! Synchronization primitives, scheduler bridge, lock diagnostics, atomics,
//! task-owned mutexes, counting semaphores, internal channels, and `Service`
//! actor mailboxes.

pub mod actor;
pub mod atomic;
pub mod bridge;
pub mod channel;
pub mod diagnostics;
pub(crate) mod hold;
pub(crate) mod ids;
pub(crate) mod interruptions;
pub(crate) mod monitor;
pub mod multi_lock;
pub mod mutex;
pub mod semaphore;
pub mod service;
pub(crate) mod wait_list;

/// Process-wide scheduler tables can outlive the last runtime. Keep
/// space for repeated bursts while it runs. At shutdown release unused
/// buckets without moving or dropping another runtime's live entries.
pub(crate) fn release_empty_map<K: Eq + std::hash::Hash, V>(
    map: &mut std::collections::HashMap<K, V>,
) {
    if map.is_empty() {
        map.shrink_to_fit();
    }
}

pub use actor::{rt_actor_enter, rt_actor_exit, rt_actor_inline_enter, rt_actor_inline_exit};
pub use atomic::{
    AtomicInt, AtomicOverflowError, RtAtomic, rt_atomic_add, rt_atomic_fetch_add, rt_atomic_free,
    rt_atomic_new, rt_atomic_read, rt_atomic_store, rt_module_atomic,
};
#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
pub use bridge::FakeClock;
pub use bridge::{
    CancelMaskGuard, Clock, DefaultSchedulerHooks, Interruption, RuntimeClock, SchedulerHooks,
    ScopeId, TaskId, TimerHandle, WaitResult, WaiterHandle, register_scheduler_hooks,
    run_in_fresh_task, scheduler_hooks,
};
pub use channel::{
    Channel, ChannelRecvError, ChannelSendError, RtChannel, rt_channel_close, rt_channel_free,
    rt_channel_new, rt_channel_recv, rt_channel_send,
};
pub use diagnostics::{
    ConfirmedCycle, CycleEdge, DumpThresholds, HoldRecord, LockDiagnostics, WaitReason, WaitRecord,
    format_task_lock_dump, global_lock_diagnostics,
};
pub use mutex::{
    MultiMutexGuard, Mutex, MutexError, MutexGrant, RawMutexCore, RtMutex, acquire_multi_cores,
    acquire_multi_cores_with_hook, rt_mutex_address, rt_mutex_destroy, rt_mutex_init,
    rt_mutex_lock, rt_mutex_lock_multi, rt_mutex_unlock, rt_mutex_unlock_multi, with_locks_2,
    with_locks_3, with_locks_4, with_locks_5, with_locks_6, with_locks_7, with_locks_8,
    with_locks_9, with_locks_10, with_locks_slice,
};
pub use semaphore::{
    NoPermit, PermitAttempt, PermitGuard, RtSemaphore, Semaphore, SemaphoreStats,
    rt_semaphore_acquire, rt_semaphore_acquire_within, rt_semaphore_free, rt_semaphore_new,
    rt_semaphore_release, rt_semaphore_try_acquire,
};
pub use service::{
    DEFAULT_MAILBOX_CAPACITY, RtService, RtServiceCallFn, RtServiceFactoryFn, Service,
    ServiceCallError, ServiceError, StartupError, rt_module_service, rt_service_call,
    rt_service_call_closure, rt_service_close, rt_service_free, rt_service_new, rt_service_serve,
    rt_service_serve_closure,
};
