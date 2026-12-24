//! Public [`Runtime`] lifecycle handle wrapping [`RuntimeInner`].

use std::io;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{RuntimeInner, install_default_runtime};
use crate::sched::OsPoller;
use crate::sched::blocking_pool::BlockingPool;
use crate::sched::sysmon::{PermitStats, RuntimeConfig, RuntimeDump};
use crate::sched::task::TaskHandle;

/// Public handle to a running Finch M:N green-thread runtime.
pub struct Runtime {
    pub(super) inner: Arc<RuntimeInner>,
}

impl Runtime {
    /// Boots a new M:N runtime with the given configuration.
    pub fn with_config(config: RuntimeConfig) -> io::Result<Self> {
        crate::sched_bridge::install_green_thread_hooks();
        // On partial startup failure Runtime::drop stops any threads
        // already running before returning the error to the host.
        let runtime = Self {
            inner: RuntimeInner::new(config)?,
        };
        runtime.inner.start_background_threads()?;
        install_default_runtime(&runtime.inner);
        Ok(runtime)
    }

    /// Boots a new M:N runtime with default configuration.
    pub fn new() -> io::Result<Self> {
        Self::with_config(RuntimeConfig::default())
    }

    /// Spawns a new stealable green thread onto the runtime.
    pub fn spawn<F>(&self, f: F) -> io::Result<TaskHandle>
    where
        F: FnOnce() + Send + 'static,
    {
        self.inner.spawn_task(f)
    }

    /// Spawns a stealable green thread directly onto a specific worker's local stealable lane.
    pub fn spawn_on_worker_stealable<F>(&self, worker_idx: usize, f: F) -> io::Result<TaskHandle>
    where
        F: FnOnce() + Send + 'static,
    {
        self.inner.spawn_task_on_worker_stealable(worker_idx, f)
    }

    /// Requests sticky cancellation on `handle` (`scope_id == 0` for untargeted cancellation).
    pub fn cancel(&self, handle: &TaskHandle, scope_id: u64) {
        self.inner.cancel_task(handle.task(), scope_id);
    }

    /// Blocks the calling OS thread until all currently live green threads finish.
    pub fn wait_idle(&self) {
        self.inner.wait_all_tasks_idle();
    }

    /// Returns a snapshot of execution permit conservation and handoff counters.
    pub fn permit_stats(&self) -> PermitStats {
        self.inner.permits.stats()
    }

    /// Returns a diagnostic snapshot of workers, queues, permits, and foreign-call states.
    pub fn dump(&self) -> RuntimeDump {
        self.inner.dump()
    }

    /// Returns a shared handle to this runtime's OS reactor (`KqueuePoller` / `IoUringPoller`).
    pub fn poller(&self) -> Arc<OsPoller> {
        Arc::clone(&self.inner.poller)
    }

    /// Returns a shared handle to this runtime's bounded `BlockingPool`.
    pub fn blocking_pool(&self) -> Arc<BlockingPool> {
        Arc::clone(&self.inner.blocking_pool)
    }

    /// Returns the total number of spawned OS workers (initial + spare).
    pub fn worker_count(&self) -> usize {
        self.inner.started.load(Ordering::SeqCst)
    }

    /// Cleanly shuts down background threads, workers, and the blocking pool.
    pub fn shutdown(self) {
        self.inner.shutdown();
    }

    /// Cleanly shuts down all threads and returns final execution permit statistics
    /// (guaranteeing `available_permits == total_permits` and `in_use_permits == 0`).
    pub fn shutdown_with_stats(self) -> PermitStats {
        self.inner.shutdown();
        self.inner.permits.stats()
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.inner.shutdown();
    }
}
