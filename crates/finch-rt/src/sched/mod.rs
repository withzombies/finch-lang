//! M:N green-thread scheduler, macOS arm64 context switching, `kqueue` poller,
//! `sysmon` monitor, bounded blocking pool, and startup CLI flags.

pub mod asm_verify;
pub mod blocking_pool;
pub mod cli_flags;
pub mod context_aarch64;
pub mod park;
pub mod poller_kqueue;
pub mod stack;
pub mod sysmon;
pub mod task;
pub mod worker;

pub use blocking_pool::{BlockingError, BlockingJobHandle, BlockingPool};
pub use cli_flags::{
    DEFAULT_PAR_MAP_LIMIT, FlagError, RuntimeFlags, current_par_map_default, parse_c_argv,
    parse_runtime_args, set_par_map_default,
};
pub use context_aarch64::{CpuContext, NativeThunkFn, TaskEntryFn};
pub use park::{
    ParkCommit, ParkState, ParkStateMachine, WaitOutcome, WakeDecision, WakeReason, WakeReasons,
};
pub use poller_kqueue::{
    EnqueueCallback, FakePoller, KqueuePoller, PollDirection, PollError, PollToken, TimerToken,
};
pub use stack::{GuardedStack, live_stack_count};
pub use sysmon::{PermitStats, RuntimeConfig, RuntimeDump, WorkerDump, WorkerState};
pub use task::{Task, TaskHandle, TaskId, TaskTerminal, UNPINNED_WORKER};
pub use worker::{
    Runtime, current_task, current_task_id, current_worker_index, park_current_task,
    rt_cancel_is_requested, rt_poll_check, rt_runtime_main, rt_scoped_mask_set, rt_sleep_ms,
    rt_yield_now, sleep_current_task, spawn_current, yield_current_task,
};
