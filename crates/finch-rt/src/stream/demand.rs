//! Worker demand for parallel stream stages.

use super::pipe::Pipe;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Account for occupied workers and the part of the queue that can run
/// before the consumer frees further in-flight slots.
pub(crate) fn worklist_demand(queued: usize, active: usize, available: usize) -> usize {
    active.saturating_add(queued.min(available))
}

/// A bounded pool or smaller in-flight window can further constrain useful
/// concurrency. Keep the advertised input window independent of this bound.
pub(crate) fn worker_ceiling(limit: usize, window: usize, pool: usize) -> usize {
    let limit = limit.min(window);
    if pool == 0 { limit } else { limit.min(pool) }
}

/// The caller just accepted one additional job. All previous workers
/// already have work when at least that many earlier jobs remain.
pub(crate) fn needs_worker(previous: usize, started: usize, limit: usize) -> bool {
    previous >= started && started < limit
}

/// A source can produce indefinitely without suspending. Give a runnable
/// worker or reader a turn even when the configured window never fills.
pub(crate) const TURN_INTERVAL: usize = 64;

/// One feeder adds jobs and starts reusable workers. The count covers jobs
/// still in the queue or in a callback, excluding published output. The pipe
/// carries ownership and synchronization, so the count needs no fences.
pub(super) struct Jobs<T> {
    pub(super) pipe: Pipe<T>,
    pending: AtomicUsize,
}

impl<T: Send> Jobs<T> {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            pipe: Pipe::new(cap, 1),
            pending: AtomicUsize::new(0),
        }
    }

    pub(super) fn sender(&self, limit: usize) -> JobSender<'_, T> {
        JobSender {
            jobs: self,
            limit,
            started: 0,
            steps: 0,
        }
    }

    pub(super) fn complete(&self) {
        self.pending.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Exactly one sender owns the input writer claim for a traversal. It is
/// created before starting any workers and wakes them on every exit path.
pub(super) struct JobSender<'a, T: Send> {
    jobs: &'a Jobs<T>,
    limit: usize,
    started: usize,
    steps: usize,
}

impl<T: Send> JobSender<'_, T> {
    pub(super) fn submit(&mut self, item: T, start: impl FnOnce() -> bool) -> bool {
        let previous = self.jobs.pending.fetch_add(1, Ordering::Relaxed);
        if self.jobs.pipe.push(item).is_err() {
            self.jobs.complete();
            return false;
        }
        self.steps += 1;
        if needs_worker(previous, self.started, self.limit) {
            if !start() {
                return false;
            }
            self.started += 1;
            self.steps = TURN_INTERVAL;
        }
        if self.steps == TURN_INTERVAL {
            self.steps = 0;
            crate::sched::yield_current_task();
        }
        true
    }

    pub(super) fn cancel(&self, cancel_output: impl FnOnce()) {
        // Workers normally drain published input before forwarding
        // cancellation. The source can cancel before the first job.
        if self.started == 0 {
            cancel_output();
        } else {
            self.jobs.pipe.cancel();
        }
    }
}

impl<T: Send> Drop for JobSender<'_, T> {
    fn drop(&mut self) {
        self.jobs.pipe.writer_done();
    }
}

#[cfg(all(test, not(any(miri, kani))))]
mod tests {
    use super::*;
    use crate::stream::elem_box::{ElemBox, I64_OPS, UNIT_OPS};
    use crate::stream::par_stage::ParMapSource;
    use crate::stream::pipe::Pull;
    use crate::stream::thunk::Closure;
    use crate::stream::{Cursor, OpenCtx, Source, with_internal_scope};
    use crate::sync::bridge::run_in_fresh_task;
    use finch_abi::CallStatus;
    use std::sync::{Arc, Mutex};

    #[derive(Clone)]
    struct PausedSource(Arc<Mutex<()>>, fn() -> Pull);

    impl Source for PausedSource {
        fn open(&self, _: &OpenCtx) -> Box<dyn Cursor> {
            Box::new(self.clone())
        }
    }

    impl Cursor for PausedSource {
        fn next(&mut self) -> Pull {
            let _pause = self.0.lock().unwrap_or_else(|e| e.into_inner());
            (self.1)()
        }
    }

    unsafe extern "C" fn cancel(_: *mut u8, _: *mut u8, _: *mut u8) -> u8 {
        CallStatus::Cancel.as_u8()
    }

    #[test]
    fn paused_input_starts_only_the_feeder_and_forwards_early_cancellation() {
        run_in_fresh_task(|_| {
            let check = |ordered: bool, pull: fn() -> Pull, reject: bool, cancelled: bool| {
                with_internal_scope(|scope| {
                    let gate = Arc::new(Mutex::new(()));
                    let pause = gate.lock().unwrap();
                    // SAFETY: The unary thunk captures no environment.
                    let f = unsafe { Closure::capture(cancel as *const (), core::ptr::null_mut()) }
                        .unwrap();
                    let map = ParMapSource {
                        up: crate::stream::SourceRef::new(Arc::new(PausedSource(
                            Arc::clone(&gate),
                            pull,
                        ))),
                        f: Arc::new(f),
                        limit: 8,
                        max_in_flight: 2,
                        ordered,
                        out_ops: UNIT_OPS,
                        pool: None,
                        depth: 1,
                    };
                    if reject {
                        scope.cancel();
                    }
                    let mut cursor = map.open(&OpenCtx {
                        scope: Arc::clone(scope),
                    });
                    let live = scope.live_count();
                    drop(pause);
                    let next = cursor.next();
                    cursor.close();
                    assert_eq!(
                        live,
                        usize::from(!reject),
                        "started idle workers before the first item"
                    );
                    assert!(matches!(
                        (cancelled, next),
                        (true, Pull::Cancel) | (false, Pull::Eof)
                    ));
                    Ok(())
                })
                .unwrap()
            };
            for ordered in [false, true] {
                check(ordered, || Pull::Eof, false, false);
                check(ordered, || Pull::Eof, true, true);
                check(ordered, || Pull::Cancel, false, true);
                check(
                    ordered,
                    || Pull::Item(ElemBox::from_pod(1_i64, I64_OPS)),
                    false,
                    true,
                );
            }
        });
    }

    #[test]
    fn consecutive_jobs_reuse_workers_and_bursts_respect_both_ceilings() {
        run_in_fresh_task(|_| {
            for (window, pool) in [(2, 0), (usize::MAX, 2)] {
                let jobs = Jobs::new(0);
                let cap = worker_ceiling(usize::MAX, window, pool);
                assert_eq!(cap, 2);
                let mut sender = jobs.sender(cap);
                for count in [1, 1, 8] {
                    for i in 0..count {
                        assert!(sender.submit(i, || true));
                    }
                    assert_eq!(sender.started, count.min(2));
                    for i in 0..count {
                        assert!(matches!(jobs.pipe.pop(), Pull::Item(value) if value == i));
                        jobs.complete();
                    }
                    assert_eq!(jobs.pending.load(Ordering::Relaxed), 0);
                }
                drop(sender);
                assert!(matches!(jobs.pipe.pop(), Pull::Eof));
            }
        });
    }
}
