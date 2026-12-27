//! M:N scheduler with arm64 and Linux x64 context switching,
//! kqueue and io_uring pollers, sysmon, blocking pool and startup flags.

#[cfg(finch_sanitize = "address")]
mod asan;
#[cfg(any(test, kani, feature = "kani-check"))]
pub(crate) mod asm_memory;
#[cfg(any(test, kani, feature = "kani-check"))]
pub mod asm_verify_arm64;
#[cfg(any(test, kani, feature = "kani-check"))]
pub(crate) mod asm_verify_x64;
pub mod blocking_pool;
pub mod cli_flags;
// The portable ABI smoke suite checks the arm64 register layout on all
// targets. The assembly and hardware tests are gated inside the module.
pub mod context_arm64;
#[cfg(any(target_arch = "x86_64", test, kani, feature = "kani-check"))]
pub mod context_x64;
pub(crate) mod native;
pub(crate) mod open_files;
#[cfg(target_arch = "aarch64")]
pub use context_arm64 as context;
#[cfg(all(target_arch = "x86_64", target_os = "linux"))]
pub use context_x64 as context;
pub(crate) mod callers;
#[cfg(any(target_os = "linux", test, kani, feature = "kani-check"))]
pub(crate) mod file_completion;
pub mod park;
pub mod poller;
pub mod poller_io_uring;
#[cfg(target_os = "macos")]
pub mod poller_kqueue;
pub(crate) mod requests;
pub(crate) mod segments;
pub mod stack;
pub mod sysmon;
pub mod task;
pub(crate) mod timers;
pub(crate) mod traps;
#[cfg(target_os = "linux")]
pub mod uring_fs;
pub mod worker;

pub use blocking_pool::{BlockingError, BlockingJobHandle, BlockingPool};
pub use cli_flags::{
    DEFAULT_PAR_MAP_LIMIT, FlagError, RuntimeFlags, current_par_map_default, parse_c_argv,
    parse_runtime_args, set_par_map_default,
};
pub use context::{CpuContext, NativeThunkFn, TaskEntryFn};
pub use park::{
    ParkCommit, ParkState, ParkStateMachine, WaitOutcome, WakeDecision, WakeReason, WakeReasons,
};
#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
pub use poller::FakePoller;
/// Active OS reactor type (`KqueuePoller` on macOS, `IoUringPoller` on Linux).
pub use poller::PlatformPoller as OsPoller;
pub use poller::{
    EnqueueCallback, PlatformPoller, PollDirection, PollError, PollToken, TimerToken,
};
#[cfg(target_os = "linux")]
pub use poller_io_uring::IoUringPoller;
#[cfg(target_os = "macos")]
pub use poller_kqueue::KqueuePoller;
pub use requests::rt_poll_word;
pub use segments::{rt_stack_call, rt_stack_remaining, rt_stack_stops};
pub use stack::{GuardedStack, live_stack_count};
pub use sysmon::{PermitStats, RuntimeConfig, RuntimeDump, WorkerDump, WorkerState};
pub use task::{Task, TaskHandle, TaskId, TaskTerminal, UNPINNED_WORKER};
pub use worker::{
    Runtime, current_task, current_task_id, current_worker_index, park_current_task,
    rt_cancel_is_requested, rt_held_cancel, rt_keep_begin, rt_keep_end, rt_key_callback_set,
    rt_poll_check, rt_runtime_main, rt_scoped_mask_set, rt_sleep_ms, rt_yield_now,
    sleep_current_task, spawn_current, yield_current_task,
};
