//! Cross-task plumbing shared by concurrent stream stages: bounded pipes,
//! stage control (early-stop + worker interruption), worker spawning, and an
//! owned `Array<T>` builder.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use core::mem::MaybeUninit;
use finch_abi::{BufferHeader, CallStatus};

use crate::arc::claim::Claim;

use crate::collections::array::{
    ElemOps, array_elem_ops_rc, array_new_cyclic, extend, next_growth_cap,
};
use crate::collections::elem::Transfer;
use crate::scope::pool::enter_stage_depth;
use crate::scope::{ChildContext, Scope};
use crate::stream::elem_box::ElemBox;
use crate::sync::bridge::{Interruption, Seat, TaskId, scheduler_hooks};
use crate::sync::monitor::{Monitor, WaitError};

/// Result of pulling one value from a cursor or pipe.
pub(crate) enum Pull<T = ElemBox> {
    /// One owned value.
    Item(T),
    /// The source is exhausted.
    Eof,
    /// The consumer or an upstream stage was cancelled.
    Cancel,
}

/// Result of a deadline-bounded pipe pop.
pub(crate) enum TimedPull<T> {
    Ready(Pull<T>),
    TimedOut,
}

struct PipeState<T> {
    q: VecDeque<T>,
    cap: usize,
    writers: usize,
    reader_closed: bool,
    cancelled: bool,
}

/// Multi-producer multi-consumer queue (`cap == 0` = unbounded) that tracks
/// live writers for end-of-stream and propagates upstream cancellation.
pub(crate) struct Pipe<T> {
    mon: Monitor<PipeState<T>>,
}

impl<T: Send> Pipe<T> {
    pub(crate) fn new(cap: usize, writers: usize) -> Self {
        Self {
            mon: Monitor::new(PipeState {
                q: VecDeque::new(),
                cap,
                writers,
                reader_closed: false,
                cancelled: false,
            }),
        }
    }

    /// Pushes `item`, parking while the pipe is full. Returns the item back
    /// if the reader closed the pipe or the writer was interrupted.
    pub(crate) fn push(&self, item: T) -> Result<(), T> {
        let mut slot = Some(item);
        let r = self.mon.wait_until(None, true, |st| {
            if st.reader_closed {
                return Some(false);
            }
            if st.cap == 0 || st.q.len() < st.cap {
                if let Some(v) = slot.take() {
                    st.q.push_back(v);
                }
                return Some(true);
            }
            None
        });
        match (r, slot) {
            (Ok(true), _) => Ok(()),
            (_, Some(v)) => Err(v),
            (_, None) => Ok(()),
        }
    }

    /// Pops one item (parks until available, end-of-stream, or cancellation).
    pub(crate) fn pop(&self) -> Pull<T> {
        match self.pop_until(None) {
            TimedPull::Ready(p) => p,
            TimedPull::TimedOut => Pull::Cancel,
        }
    }

    /// Pops one item, giving up at `deadline_ns` (monotonic nanoseconds).
    pub(crate) fn pop_until(&self, deadline_ns: Option<u64>) -> TimedPull<T> {
        // An always-ready queue can otherwise run through every queued
        // job before the worker notices a cancellation or a pending yield.
        if crate::sched::worker::interrupted_at_poll() {
            return TimedPull::Ready(Pull::Cancel);
        }
        let r = self.mon.wait_until(deadline_ns, true, |st| {
            if let Some(v) = st.q.pop_front() {
                return Some(Pull::Item(v));
            }
            if st.cancelled {
                return Some(Pull::Cancel);
            }
            if st.writers == 0 || st.reader_closed {
                return Some(Pull::Eof);
            }
            None
        });
        match r {
            Ok(p) => TimedPull::Ready(p),
            Err(WaitError::TimedOut) => TimedPull::TimedOut,
            Err(WaitError::Interrupted(_)) => TimedPull::Ready(Pull::Cancel),
        }
    }

    /// Marks one writer finished (end-of-stream once all writers finish).
    pub(crate) fn writer_done(&self) {
        self.mon
            .update(|st| st.writers = st.writers.saturating_sub(1));
    }

    /// Propagates upstream cancellation to the reader.
    pub(crate) fn cancel(&self) {
        self.mon.update(|st| st.cancelled = true);
    }

    /// Closes the read side: rejects future pushes and releases queued items.
    pub(crate) fn close_reader(&self) {
        let dropped = self.mon.update(|st| {
            st.reader_closed = true;
            core::mem::take(&mut st.q)
        });
        drop(dropped);
    }
}

/// RAII writer registration calling [`Pipe::writer_done`] exactly once, even
/// if the owning worker closure is dropped without ever running.
pub(crate) struct WriterGuard<T: Send> {
    pipe: Arc<Pipe<T>>,
}

impl<T: Send> WriterGuard<T> {
    pub(crate) fn new(pipe: Arc<Pipe<T>>) -> Self {
        Self { pipe }
    }

    pub(crate) fn pipe(&self) -> &Arc<Pipe<T>> {
        &self.pipe
    }
}

impl<T: Send> Drop for WriterGuard<T> {
    fn drop(&mut self) {
        self.pipe.writer_done();
    }
}

struct CtlState {
    stopped: bool,
    tasks: Vec<TaskId>,
}

/// Early-stop control for a stage's worker tasks.
///
/// `stop()` is idempotent and never parks: it marks the stage stopped and
/// interrupts every registered worker so parked producers exit promptly and
/// the enclosing scope's drain finishes.
pub(crate) struct StageCtl {
    st: Mutex<CtlState>,
}

impl StageCtl {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            st: Mutex::new(CtlState {
                stopped: false,
                tasks: Vec::new(),
            }),
        })
    }

    /// Registers `task` as a live worker; `None` if the stage already stopped.
    pub(crate) fn enter(self: &Arc<Self>, task: TaskId) -> Option<CtlGuard> {
        let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.stopped {
            return None;
        }
        st.tasks.push(task);
        Some(CtlGuard {
            ctl: Arc::clone(self),
            task,
        })
    }

    /// Stops the stage and interrupts all live workers (non-parking).
    pub(crate) fn stop(&self) {
        let tasks = {
            let mut st = self.st.lock().unwrap_or_else(|e| e.into_inner());
            if st.stopped {
                return;
            }
            st.stopped = true;
            core::mem::take(&mut st.tasks)
        };
        let hooks = scheduler_hooks();
        for t in tasks {
            hooks.notify_task_interrupted(t, Interruption::Cancelled);
        }
    }
}

/// Live-worker registration removed on drop.
pub(crate) struct CtlGuard {
    ctl: Arc<StageCtl>,
    task: TaskId,
}

impl Drop for CtlGuard {
    fn drop(&mut self) {
        let mut st = self.ctl.st.lock().unwrap_or_else(|e| e.into_inner());
        st.tasks.retain(|t| *t != self.task);
    }
}

/// Spawns a stage worker as a child of `scope`, registered with `ctl` and
/// running at pipeline `depth`. Returns `false` if the scope refused admission
/// (the closure — and every guard it owns — is dropped immediately).
///
/// The tasks of one stream hand every item to each other. On different threads
/// each item can cost a wake, so they start next to each other.
pub(crate) fn spawn_stage_worker<F>(
    scope: &Arc<Scope>,
    ctl: &Arc<StageCtl>,
    depth: u32,
    f: F,
) -> bool
where
    F: FnOnce() + Send + 'static,
{
    spawn_stage_worker_at(Seat::Near, scope, ctl, depth, f)
}

/// Like [`spawn_stage_worker`], for a worker whose calls may be long.
pub(crate) fn spawn_stage_worker_at<F>(
    seat: Seat,
    scope: &Arc<Scope>,
    ctl: &Arc<StageCtl>,
    depth: u32,
    f: F,
) -> bool
where
    F: FnOnce() + Send + 'static,
{
    let ctl = Arc::clone(ctl);
    scope.spawn_at(seat, stage_work(ctl, depth, f)).is_some()
}

fn stage_work<F>(ctl: Arc<StageCtl>, depth: u32, f: F) -> impl FnOnce(&ChildContext) + Send
where
    F: FnOnce() + Send + 'static,
{
    move |cx| {
        let Some(_reg) = ctl.enter(cx.task_id()) else {
            return;
        };
        let _depth = enter_stage_depth(depth);
        f();
    }
}

/// Incrementally builds an owned Finch `Array<T>` from [`ElemBox`] values.
pub(crate) struct ArrayBuilder {
    buf: Claim,
    ops: ElemOps,
}

// SAFETY: A partial batch moves with its exclusive task-local cursor.
// The buffer is never lent to another task. Published elements arrive
// from an upstream producer only after promotion.
// KANI: proof_stream_pipe_and_array_builder
unsafe impl Send for ArrayBuilder {}

/// Cyclic arrays need their descriptor from the first push. A batch limit
/// can be arbitrarily large, so start within the usual first growth step.
pub(crate) fn initial_batch_capacity(limit: usize) -> usize {
    limit.clamp(1, next_growth_cap(0, 1))
}

impl ArrayBuilder {
    pub(crate) fn new(mut ops: ElemOps, cyclic: bool, cap_hint: usize) -> Self {
        ops.ownership.reaches_cycle |= cyclic;
        let buf = if cyclic {
            array_new_cyclic(initial_batch_capacity(cap_hint), ops)
        } else {
            core::ptr::null_mut()
        };
        // SAFETY: The new array transfers its only claim, or is empty.
        // KANI: proof_stream_pipe_and_array_builder
        let buf = unsafe { Claim::take(buf.cast()) };
        Self { buf, ops }
    }

    /// Moves an item to the end. Ignore vacant slots.
    ///
    /// # Safety
    /// A live item must be the same concrete Finch element type as the
    /// builder. Size and alignment alone cannot distinguish Int from a
    /// handle or identify the ARC fields of a record.
    // KANI: proof_array_builder_publication
    #[cfg_attr(kani, kani::requires(!item.is_live() || item.compatible_storage(&self.ops)))]
    pub(crate) unsafe fn push(&mut self, mut item: ElemBox) {
        if !item.is_live() {
            return;
        }
        debug_assert!(item.compatible_storage(&self.ops));
        let old = core::mem::take(&mut self.buf).into_raw().cast();
        // SAFETY: The builder is the buffer's only owner. The caller supplies
        // a matching live value, whose claim moves into the new slot. The
        // result has the claim on the buffer.
        // KANI: proof_array_builder_publication
        self.buf = unsafe {
            let grown = extend(old, &self.ops, item.as_ptr(), 1, Transfer::Move);
            Claim::take(grown.cast())
        };
        item.forget_value();
    }

    #[cfg(any(kani, feature = "kani-check"))]
    pub(crate) fn buffer(&self) -> *mut BufferHeader {
        self.buf.as_ptr().cast()
    }

    /// Transfers the finished `+1` array to the caller.
    pub(crate) fn finish(self) -> *mut BufferHeader {
        self.buf.into_raw().cast()
    }

    /// Keep the owning pointer intact. Storing just its address in a
    /// machine word loses the provenance needed by the array release hook.
    pub(crate) fn finish_item(self) -> ElemBox {
        let ops = ElemOps {
            ownership: self.ops.ownership,
            ..array_elem_ops_rc()
        };
        let buffer = self.finish();
        // SAFETY: The finished array transfers its sole buffer claim (or
        // null) to the matching ARC slot, preserving the pointer itself.
        // KANI: proof_stream_pipe_and_array_builder
        unsafe { ElemBox::from_owned((&raw const buffer).cast(), ops) }
    }
}

/// Commit a completion to one output slot. Empty success and cancellation
/// both write null, but their statuses must remain distinct.
#[cfg_attr(kani, kani::modifies(slot))]
#[cfg_attr(kani, kani::ensures(|status| crate::kani_proofs::array_output::committed(
    old(crate::kani_proofs::array_output::identity(&result)), slot, *status
)))]
pub(crate) fn write_array_result(
    result: Result<Claim, ()>,
    slot: &mut MaybeUninit<*mut BufferHeader>,
) -> u8 {
    match result {
        Ok(array) => {
            slot.write(array.into_raw().cast());
            CallStatus::Ok.as_u8()
        }
        Err(()) => {
            slot.write(core::ptr::null_mut());
            CallStatus::Cancel.as_u8()
        }
    }
}

/// Both stream collection and parallel map transfer the completed array
/// once. If the caller declines the output, the builder releases it.
///
/// # Safety
/// A non-null output must be writable for one pointer. Its previous
/// contents need not be initialized and convey no claim to the runtime.
// KANI: proof_array_builder_publication
#[cfg_attr(kani, kani::requires(out.is_null() || kani::mem::can_write(out)))]
pub(crate) unsafe fn finish_array(
    result: Result<ArrayBuilder, ()>,
    out: *mut *mut BufferHeader,
) -> u8 {
    // SAFETY: The caller lends an optional, exclusively writable slot.
    // KANI: proof_array_builder_publication
    let slot = unsafe { out.cast::<MaybeUninit<_>>().as_mut() };
    match slot {
        Some(slot) => write_array_result(result.map(|builder| builder.buf), slot),
        None if result.is_ok() => CallStatus::Ok.as_u8(),
        None => CallStatus::Cancel.as_u8(),
    }
}

#[cfg(test)]
mod array_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::array::{array_elem_ops_copy, rt_array_len};
    use finch_abi::ObjHeader;

    #[test]
    fn a_finished_batch_retains_its_buffer_pointer_until_final_release() {
        let ops = array_elem_ops_copy::<i64>();
        let mut batch = ArrayBuilder::new(ops, false, 2);
        // SAFETY: The item and batch use the same i64 layout and operations.
        unsafe { batch.push(ElemBox::scalar(42_i64)) };
        let item = batch.finish_item();
        let copy = item.clone_value();
        drop(item);
        // SAFETY: finish_item produced a buffer slot. The read borrows
        // the copy's claim until the next length check completes.
        let buffer = unsafe { copy.read_prefix::<*mut BufferHeader>() }.unwrap();
        // SAFETY: The copy still owns a populated array.
        assert_eq!(unsafe { rt_array_len(buffer) }, 1);
        drop(copy);
    }

    #[test]
    fn cyclic_batches_grow_with_the_items_received() {
        let ops = array_elem_ops_copy::<i64>();
        assert_eq!(initial_batch_capacity(usize::MAX), 4);
        let mut batch = ArrayBuilder::new(ops, true, 64);
        // SAFETY: The item and batch use the same i64 layout and operations.
        unsafe { batch.push(ElemBox::scalar(7_i64)) };
        let first = batch.finish();
        // SAFETY: The builder transfers a live array and its only claim.
        let cap = unsafe {
            let cap = (*first).cap;
            crate::arc::header::rt_rc_dec(first.cast::<ObjHeader>());
            cap
        };
        assert!(cap <= 4, "one item reserved {cap} slots");
    }
}
