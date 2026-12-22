//! Ring admission and completion ordering, independent of the kernel interface.
use std::collections::VecDeque;
use std::ops::DerefMut;

/// A failed SQ push accepts no entry. Flushing a full ring may submit older
/// entries without making any room. Only a successful push commits this one.
pub(crate) fn push<Q, E>(
    queue: &mut Q,
    mut try_push: impl FnMut(&mut Q) -> bool,
    flush: impl FnOnce(&mut Q) -> Result<(), E>,
    full: E,
) -> Result<(), E> {
    if try_push(queue) {
        return Ok(());
    }
    flush(queue)?;
    if try_push(queue) { Ok(()) } else { Err(full) }
}

/// The ring lock serializes consumers. Producers can still enqueue during
/// staging, including while the kernel flushes an earlier batch. Restore only
/// the unaccepted suffix ahead of those arrivals. Replaying an accepted op
/// could let the first CQE release storage while a duplicate still uses it.
pub(crate) fn drain<T, E, Guard: DerefMut<Target = VecDeque<T>>>(
    pending: impl Fn() -> Guard,
    mut stage: impl FnMut(&T) -> Result<(), E>,
) -> Result<(), E> {
    let mut batch = std::mem::take(&mut *pending());
    while let Some(command) = batch.front() {
        if let Err(error) = stage(command) {
            let mut waiting = pending();
            batch.append(&mut waiting);
            *waiting = batch;
            return Err(error);
        }
        batch.pop_front();
    }
    Ok(())
}

/// Submission can make partial progress before an error. Harvest the CQ
/// after either attempt and deliver everything removed from it before
/// reporting failure. Callbacks and owner teardown run outside the ring lock.
pub(crate) fn poll<R, B, E, Guard: DerefMut<Target = R>>(
    state: impl FnOnce() -> Guard,
    mut ready: B,
    wait: impl FnOnce(&mut R) -> Result<(), E>,
    mut reap: impl FnMut(&mut R, &mut B) -> bool,
    rearm: impl FnOnce(&mut R) -> Result<(), E>,
    dispatch: impl FnOnce(B) -> usize,
) -> Result<usize, E> {
    let status = {
        let mut ring = state();
        let result = wait(&mut ring);
        let woke = reap(&mut ring, &mut ready);
        if woke && result.is_ok() {
            let result = rearm(&mut ring);
            reap(&mut ring, &mut ready);
            result
        } else {
            result
        }
    };
    let count = dispatch(ready);
    status.map(|()| count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn short_flushes_restore_only_the_unaccepted_fifo_suffix() {
        // Duplicate a producer's interleaving synchronously so there is no
        // scheduling or kernel timing assumption. Each command owns storage.
        let pending = Mutex::new(VecDeque::from([Box::new(1), Box::new(2), Box::new(3)]));
        let mut accepted = Vec::new();
        for (arrival, response) in [(4, Err("interrupted")), (5, Ok(()))] {
            let mut space = usize::from(arrival == 4);
            let result = drain(
                || lock(&pending),
                |op| {
                    push(
                        &mut space,
                        |slots| {
                            if *slots == 0 {
                                return false;
                            }
                            *slots -= 1;
                            accepted.push(**op);
                            true
                        },
                        |_| {
                            // The producer lock must not span submission.
                            let mut q = pending.try_lock().expect("producer lock held");
                            q.push_back(Box::new(arrival));
                            response
                        },
                        "busy",
                    )
                },
            );
            assert_eq!(result, response.and(Err("busy")));
            assert_eq!(accepted, [1]);
        }
        drain(
            || lock(&pending),
            |op| {
                accepted.push(**op);
                Ok::<(), ()>(())
            },
        )
        .expect("the retry must make progress");
        assert_eq!(accepted, [1, 2, 3, 4, 5]);
        assert!(lock(&pending).is_empty());
    }

    #[test]
    fn rearm_failure_still_dispatches_both_batches_outside_lock() {
        let ring = Mutex::new(0);
        let mut delivered = Vec::new();
        let result = poll(
            || lock(&ring),
            Vec::new(),
            |_| Ok(()),
            |batch, ready| {
                *batch += 1;
                ready.push(*batch);
                true
            },
            |_| Err("short submit"),
            |ready| {
                assert!(ring.try_lock().is_ok());
                delivered = ready;
                delivered.len()
            },
        );
        assert_eq!(result, Err("short submit"));
        assert_eq!(delivered, [1, 2]);
    }
}
