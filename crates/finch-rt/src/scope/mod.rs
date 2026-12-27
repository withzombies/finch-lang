//! Structured concurrency scopes, grouped cancellation handles, and same-task
//! timeout boundaries.

pub(crate) mod admission;
pub mod cancellation;
pub(crate) mod claim;
pub mod context;
pub mod deadline;
pub(crate) mod nesting;
pub(crate) mod origins;
pub mod owned_par;
pub mod pool;
pub mod race;
#[allow(clippy::module_inception)]
pub mod scope;
pub mod signals;
pub mod timeout;

pub use cancellation::{
    BodyOutcome, Cancellation, CancellationError, WithCancellationOutcome, with_cancellation,
};
pub use claim::{rt_claim_finish, rt_par_claim, rt_scope_claim_next};
pub use scope::{
    ChildContext, ChildHandle, ChildOutcome, JoinOutcome, Payload, RtChild, RtChildEntryFn,
    RtScope, Scope, ScopeExitOutcome, SecondaryErrorInfo, rt_scope_begin, rt_scope_cancel,
    rt_scope_drain, rt_scope_end, rt_scope_hold_next, rt_scope_signal_err, rt_scope_spawn,
    rt_task_join, with_scope,
};
pub use timeout::{
    RtTimeoutBodyFn, TimeoutError, WithTimeoutOutcome, rt_scope_with_timeout,
    rt_timeout_call_three_exit, with_timeout, with_timeout_on_clock,
};
