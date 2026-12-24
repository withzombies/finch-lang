//! A blocking read can end after its caller stopped waiting. Both sides agree
//! here on who has the result, so an effect without a taker can be undone.

use super::{IoError, call_blocking_owned, map_blocking_err};
use std::sync::{Arc, Mutex, MutexGuard};

enum State<T> {
    Waiting,
    Left,
    Done(Result<T, IoError>),
}

pub(super) struct Handoff<T>(Mutex<State<T>>);

impl<T> Handoff<T> {
    fn state(&self) -> MutexGuard<'_, State<T>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn is_awaited(&self) -> bool {
        matches!(*self.state(), State::Waiting)
    }

    #[cfg(all(test, not(any(miri, kani))))]
    pub(super) fn leave(&self) {
        *self.state() = State::Left;
    }

    /// Run `commit` only if the caller still waits. Then the caller gets its
    /// result, even if it is cancelled at this moment.
    pub(super) fn deliver(&self, commit: impl FnOnce() -> Result<T, IoError>) {
        let mut state = self.state();
        if matches!(*state, State::Waiting) {
            *state = State::Done(commit());
        }
    }
}

/// Run `job` on a blocking thread. It delivers a result or returns an error.
pub(super) fn call<T: Send + 'static>(
    job: impl FnOnce(&Handoff<T>) -> Result<(), IoError> + Send + 'static,
) -> Result<T, IoError> {
    let handoff = Arc::new(Handoff(Mutex::new(State::Waiting)));
    let given = Arc::clone(&handoff);
    let ended = call_blocking_owned(move || job(&given))
        .map_err(map_blocking_err)
        .and_then(|result| result);
    let state = std::mem::replace(&mut *handoff.state(), State::Left);
    match state {
        State::Done(result) => result,
        _ => Err(ended.err().unwrap_or(IoError::Cancelled)),
    }
}
