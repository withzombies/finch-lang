use super::*;
use crate::sync::run_in_fresh_task;
use std::thread::{self, JoinHandle};

#[test]
fn reply_published_before_first_wait_can_race_shutdown() {
    run_in_fresh_task(|_| {
        let service = Service::<()>::new();
        let slot = ReplySlot::new();
        slot.mark_dispatched();
        assert_eq!(slot.publish(42), (None, None));
        let mut calls = 0;
        let before_read = || {
            calls += 1;
            // The observer may need both locks to drive shutdown.
            assert!(service.inner.try_lock().is_ok());
            assert!(slot.state.try_lock().is_ok());
            assert!(slot.close_after_dispatch().is_none());
        };
        assert_eq!(service.wait_reply(1, &slot, Some(before_read)), Ok(42));
        assert_eq!(calls, 1);
    });
}

fn queue_caller(
    service: &Service<()>,
    position: usize,
) -> JoinHandle<Result<(), ServiceCallError>> {
    let caller = service.clone();
    let task = thread::spawn(move || run_in_fresh_task(|_| caller.reserve().map(drop)));
    while service.inner.lock().unwrap().capacity_waiters.len() < position {
        assert!(!task.is_finished(), "caller bypassed a full mailbox");
        thread::yield_now();
    }
    task
}

#[test]
fn cancelled_woken_caller_passes_the_only_slot_to_the_next_waiter() {
    let hooks = scheduler_hooks();
    let service = Service::<()>::with_capacity(1);
    {
        // Act as the owner of a full mailbox. Nothing else will free a slot.
        let mut state = service.inner.lock().unwrap();
        state.lifecycle = ServiceLifecycle::Running {
            owner_task_id: hooks.current_task_id(),
        };
        state.queue.push_back(MailboxEntry {
            entry_id: 0,
            slot: ReplySlot::<()>::new(),
            job: Box::new(|_| None),
        });
    }
    let writer = queue_caller(&service, 1);
    let reader = queue_caller(&service, 2);
    let next = {
        // Keep the lock until the head is both awake and cancelled. It can
        // only observe that cancellation after reacquiring the lock.
        let mut state = service.inner.lock().unwrap();
        state.queue.pop_front();
        let first = state.next_waiter().unwrap();
        let second = state.capacity_waiters[1];
        assert!(hooks.wait_is_pending(second));
        assert!(hooks.wake_waiter(&first));
        hooks.notify_task_interrupted(first.task_id, Interruption::Cancelled);
        second
    };
    assert_eq!(
        writer.join().unwrap(),
        Err(ServiceCallError::Interrupted(Interruption::Cancelled))
    );
    // A missed handoff must fail the test without leaving the reader parked.
    let stranded = hooks.wait_is_pending(next);
    if stranded {
        hooks.wake_waiter(&next);
    }
    assert_eq!(reader.join().unwrap(), Ok(()));
    assert!(!stranded, "cancellation lost the only admission wake");
    assert!(service.inner.lock().unwrap().capacity_waiters.is_empty());
}
