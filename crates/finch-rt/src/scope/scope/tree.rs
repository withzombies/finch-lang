//! Scope links can be deeper than the native stack of a task or timer
//! thread. Traverse in both directions without recursive calls.

use super::{Scope, ScopeInner, run_cancel_hook};
use crate::sync::bridge::{Interruption, TaskId, WaiterHandle, scheduler_hooks};
use std::sync::{Arc, Weak};

/// Mark children under the scope lock, then notify them after releasing it.
/// Sending a notification or closing a nested scope can itself run cleanup.
pub(super) struct ChildCancellation {
    tasks: Vec<TaskId>,
    nested: Vec<Arc<Scope>>,
    join_waiters: Vec<WaiterHandle>,
    /// A cancelled child runs on the owner's task. Interrupt that task for
    /// this scope only, because the owner continues after the scope ends.
    owner: bool,
}

impl ScopeInner {
    pub(super) fn cancel_children(&mut self, except: Option<u64>) -> ChildCancellation {
        self.admission.close();
        let mut tasks = Vec::new();
        let mut join_waiters = Vec::new();
        let mut owner = false;
        let except = except.and_then(Self::child_index);
        for (index, child) in self.children.iter_mut().enumerate() {
            let slot = &mut child.slot;
            if Some(index) != except {
                tasks.extend(slot.cancel());
                owner |= slot.runs_on_owner();
            }
            // A parent can be joining a different child from the one that failed.
            join_waiters.append(&mut slot.join_waiters);
        }
        ChildCancellation {
            tasks,
            // Pop the oldest live child first during the depth-first walk.
            nested: self
                .child_scopes
                .iter()
                .rev()
                .filter_map(Weak::upgrade)
                .collect(),
            join_waiters,
            owner,
        }
    }
}
impl ChildCancellation {
    /// Close each scope before descending. Deliver interrupts to its tasks
    /// only after all nested scopes have closed. Keep the child alive until
    /// that delivery completes, without holding two scope locks at once.
    pub(super) fn notify(mut self, scope: &Scope, failed: bool) {
        let mut parents = Vec::new();
        loop {
            if let Some(child) = self.nested.pop() {
                if let Some(next) = child.begin_cancellation() {
                    parents.push((self, child));
                    self = next;
                }
            } else if let Some((parent, child)) = parents.pop() {
                self.deliver(&child, false);
                self = parent;
            } else {
                self.deliver(scope, failed);
                return;
            }
        }
    }

    fn deliver(self, scope: &Scope, failed: bool) {
        let hooks = scheduler_hooks();
        for task in self.tasks {
            hooks.notify_task_interrupted(task, Interruption::Cancelled);
        }
        if failed || self.owner {
            scope.notify_owner_targeted();
        }
        for waiter in self.join_waiters {
            hooks.wake_waiter(&waiter);
        }
    }
}

impl Scope {
    /// Closes admission and requests cancellation on all unfinished children
    /// and nested child scopes without waiting for them to exit.
    pub fn cancel(&self) {
        if let Some(batch) = self.begin_cancellation() {
            batch.notify(self, false);
        }
    }

    fn begin_cancellation(&self) -> Option<ChildCancellation> {
        let (cancellation, hooks) = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !inner.admission.cancel() {
                return None;
            }
            (
                inner.cancel_children(None),
                std::mem::take(&mut inner.cancel_hooks),
            )
        };
        for hook in hooks {
            run_cancel_hook(hook);
        }
        Some(cancellation)
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        // A retained leaf can hold the last strong reference to each
        // ancestor. Stop at the first scope that another owner still uses.
        let mut link = self.parent.take();
        while let Some(mut parent) = link.and_then(Arc::into_inner) {
            link = parent.parent.take();
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::thread;

    const DEPTH: usize = if cfg!(miri) { 8 } else { 8192 };

    #[test]
    fn a_panicking_hook_cannot_strand_the_timeout_owner_or_skip_nested_scopes() {
        use crate::scope::{BodyOutcome, TimeoutError, WithTimeoutOutcome, with_timeout_on_clock};
        use crate::sync::{FakeClock, WaitResult};

        let clock = FakeClock::new(0);
        let hooks = scheduler_hooks();
        let (send, recv) = std::sync::mpsc::channel();
        let result = with_timeout_on_clock(10, &clock, None, |scope| {
            let nested = Scope::begin(Some(Arc::clone(scope)));
            scope.register_on_cancel(Arc::new(|| panic!("first cancellation hook")));
            scope.register_on_cancel(Arc::new(move || {
                send.send(hooks.current_task_id()).unwrap()
            }));

            let waiter = hooks.create_waiter();
            assert_eq!(clock.advance_and_fire_ms(10), 1);
            assert_eq!(recv.try_recv(), Ok(waiter.task_id));
            assert!(nested.is_cancelled());
            let cause = Interruption::Targeted(scope.id());
            // Verify delivery before parking so a missed wake cannot hang the test.
            assert_eq!(hooks.check_interruption(), Some(cause));
            assert_eq!(
                hooks.park_waiter(&waiter, true),
                WaitResult::Interrupted(cause)
            );
            hooks.retire_waiter(&waiter);
            nested.drain();
            nested.end();
            BodyOutcome::<(), ()>::Interrupted(cause)
        });
        assert_eq!(
            result,
            WithTimeoutOutcome::Result(Err(TimeoutError::Expired))
        );
        assert_eq!(hooks.check_interruption(), None);
    }

    #[test]
    fn drain_runs_later_hooks_after_reentrant_release_and_hook_panics() {
        struct Reenter(Weak<Scope>, std::sync::mpsc::Sender<&'static str>);
        impl Drop for Reenter {
            fn drop(&mut self) {
                let send = self.1.clone();
                self.0
                    .upgrade()
                    .unwrap()
                    .register_on_cancel(Arc::new(move || {
                        send.send("late").unwrap();
                        panic!("hook registered during drain");
                    }));
                self.1.send("released").unwrap();
                panic!("dropping hook capture");
            }
        }
        let scope = Scope::begin(None);
        let (send, recv) = std::sync::mpsc::channel();
        let capture = Reenter(Arc::downgrade(&scope), send.clone());
        scope.register_on_cancel(Arc::new(move || {
            capture.1.send("first").unwrap();
            panic!("drain hook");
        }));
        scope.register_on_cancel(Arc::new(move || send.send("last").unwrap()));
        scope.drain();
        scope.end();
        assert_eq!(
            recv.try_iter().collect::<Vec<_>>(),
            ["first", "late", "released", "last"]
        );
    }

    #[test]
    fn cancellation_closes_nested_scopes_once_in_registration_order() {
        let top = Scope::begin(None);
        let a = Scope::begin(Some(top.clone()));
        let b = Scope::begin(Some(top.clone()));
        let a1 = Scope::begin(Some(a.clone()));
        let calls = Arc::new(Mutex::new(Vec::new()));
        for (name, scope) in [("root", &top), ("a", &a), ("b", &b), ("a1", &a1)] {
            let calls = calls.clone();
            let weak = Arc::downgrade(scope);
            scope.register_on_cancel(Arc::new(move || {
                let active = weak.upgrade().unwrap();
                assert!(!active.is_admission_open());
                calls.lock().unwrap().push(name);
            }));
        }
        top.cancel();
        top.cancel();
        assert_eq!(*calls.lock().unwrap(), ["root", "a", "a1", "b"]);
        let late = Scope::begin(Some(b.clone()));
        assert!(late.is_cancelled());
        assert!(!late.is_admission_open());
        for scope in [late, a1, b, a, top] {
            scope.drain();
            scope.end();
        }
    }

    #[test]
    fn cancellation_can_visit_a_deep_tree_on_a_small_native_stack() {
        thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let mut chain = vec![Scope::begin(None)];
                let closed = Arc::new(AtomicUsize::new(0));
                for n in 0..DEPTH {
                    let child = Scope::begin(Some(chain[n].clone()));
                    let count = closed.clone();
                    child.register_on_cancel(Arc::new(move || {
                        count.fetch_add(1, Ordering::Relaxed);
                    }));
                    chain.push(child);
                }
                chain[0].cancel();
                assert_eq!(closed.load(Ordering::Relaxed), DEPTH);
                while let Some(scope) = chain.pop() {
                    assert!(scope.is_cancelled());
                    scope.drain();
                    scope.end();
                }
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn dropping_the_last_leaf_stops_at_a_shared_parent() {
        thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let shared = Scope::begin(None);
                let first = Scope::begin(Some(shared.clone()));
                let root = Arc::downgrade(&first);
                let mut leaf = first;
                for _ in 0..DEPTH {
                    leaf = Scope::begin(Some(leaf));
                }
                assert_eq!(root.strong_count(), 1);
                drop(leaf);
                assert_eq!(root.strong_count(), 0);
                assert_eq!(Arc::strong_count(&shared), 1);
                assert!(shared.is_admission_open());
                shared.drain();
                shared.end();
            })
            .unwrap()
            .join()
            .unwrap();
    }
}
