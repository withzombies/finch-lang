//! Keep OS calls out of user Drop and onExit bodies. A disposal hook only
//! queues owned Rust data. The current worker drains its queue after the
//! outermost mask and ARC destruction worklist have both ended. Started
//! tasks are pinned to one worker. Keep queues distinct even if a masked
//! scope drain switches tasks on that worker.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};

use crate::sched::task::TaskId;
use crate::sched::worker::{WorkerForeignGuard, current_task};

type Actions = VecDeque<Box<dyn FnOnce()>>;

thread_local! {
    static PENDING: RefCell<BTreeMap<Option<TaskId>, Actions>> = const { RefCell::new(BTreeMap::new()) };
}

/// Actions may capture an owned path or a native handle ID, never Finch storage.
pub(crate) fn defer(action: impl FnOnce() + 'static) {
    let owner = current_task().map(|task| task.id);
    PENDING.with(|queues| {
        queues
            .borrow_mut()
            .entry(owner)
            .or_default()
            .push_back(Box::new(action));
    });
    flush(false);
}

/// Called at a cleanup boundary or just before terminal publication.
pub(crate) fn flush(terminal: bool) {
    if PENDING.with(|queues| queues.borrow().is_empty()) {
        return;
    }
    let task = current_task();
    if !terminal
        && (crate::arc::worklist::is_destroying()
            || task
                .as_ref()
                .is_some_and(|task| task.park.is_cancel_masked()))
    {
        return;
    }
    let owner = task.map(|task| task.id);
    if let Some(actions) = PENDING.with(|queues| queues.borrow_mut().remove(&owner)) {
        let _foreign = WorkerForeignGuard::enter();
        for action in actions {
            action();
        }
    }
}

#[cfg(all(test, not(miri)))]
mod tests {
    use super::*;
    use crate::sched::sysmon::RuntimeConfig;
    use crate::sched::task::TaskTerminal;
    use crate::sched::worker::{Runtime, rt_scoped_mask_set, yield_current_task};
    use std::sync::{Arc, Mutex, mpsc};

    fn mask(value: u8) -> u8 {
        // SAFETY: Passing null selects the current green thread.
        unsafe { rt_scoped_mask_set(core::ptr::null_mut(), value) }
    }

    #[test]
    fn disposal_waits_for_the_owning_tasks_outer_mask_or_terminal() {
        let rt = Runtime::with_config(RuntimeConfig {
            worker_permits: 1,
            max_spare_workers: 0,
            ..RuntimeConfig::default()
        })
        .unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let (ready, waiting) = mpsc::channel();
        let owner_log = log.clone();
        let owner = rt
            .spawn(move || {
                assert_eq!(mask(1), 0);
                for n in [1, 2] {
                    let sink = owner_log.clone();
                    defer(move || sink.lock().unwrap().push(n));
                }
                assert_eq!(mask(1), 1);
                ready.send(()).unwrap();
                let task = current_task().unwrap();
                while !task.park.is_cancel_sticky() {
                    yield_current_task();
                }
                assert_eq!(owner_log.lock().unwrap().clone(), [0]);
                assert_eq!(mask(0), 1);
                assert_eq!(owner_log.lock().unwrap().clone(), [0]);
                assert_eq!(mask(0), 1);
                assert_eq!(owner_log.lock().unwrap().clone(), [0, 1, 2]);
                assert_eq!(mask(1), 0);
                defer(move || owner_log.lock().unwrap().push(3));
            })
            .unwrap();
        waiting
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        let other_log = log.clone();
        let other = rt
            .spawn(move || defer(move || other_log.lock().unwrap().push(0)))
            .unwrap();
        assert_eq!(other.join_blocking(), TaskTerminal::Completed);
        rt.cancel(&owner, 0);
        assert_eq!(owner.join_blocking(), TaskTerminal::Completed);
        assert_eq!(*log.lock().unwrap(), [0, 1, 2, 3]);
        rt.shutdown();
    }
}
