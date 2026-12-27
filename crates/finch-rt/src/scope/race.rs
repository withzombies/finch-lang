//! `tasks.parRace(a, b)`: runs two closures concurrently in a child scope;
//! the first to finish wins, the loser is cancelled, and the scope is drained
//! before returning.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use finch_abi::{CallStatus, RtNullaryThunk};

use crate::collections::array::ElemOps;
use crate::scope::scope::Scope;
use crate::stream::elem_box::{ElemBox, read_ops};
use crate::stream::thunk::Closure;
use crate::sync::monitor::Monitor;

/// Pure winner-claim step: exactly one caller observes `true`.
pub(crate) fn race_claim(winner: &AtomicBool) -> bool {
    winner
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
}

#[derive(Default)]
struct RaceState {
    value: Option<ElemBox>,
    finished: usize,
}

/// Runs two zero-argument closures as racing children; returns the winner's
/// value or `Err` if neither produced one (both cancelled / caller interrupted).
fn race(
    a: Closure<RtNullaryThunk>,
    b: Closure<RtNullaryThunk>,
    out_ops: ElemOps,
) -> Result<ElemBox, ()> {
    let _external_wake = crate::sync::actor::waits::interruptible();
    let scope = Scope::begin_boundary(None).map_err(|_| ())?;
    let state = Arc::new(Monitor::new(RaceState::default()));
    let winner = Arc::new(AtomicBool::new(false));
    let mut spawned = 0usize;
    for f in [a, b] {
        let st = Arc::clone(&state);
        let won = Arc::clone(&winner);
        let sc = Arc::clone(&scope);
        let ok = scope
            .spawn(move |_cx| {
                let r = f.call0(out_ops);
                let mut claimed = false;
                if let Ok(mut v) = r
                    && race_claim(&won)
                {
                    v.promote();
                    st.update(|s| s.value = Some(v));
                    claimed = true;
                }
                if claimed {
                    // Interrupt the loser promptly.
                    sc.cancel();
                }
                st.update(|s| s.finished += 1);
            })
            .is_some();
        if ok {
            spawned += 1;
        }
    }
    let waited = state.wait_until(None, true, |s| {
        if let Some(v) = s.value.take() {
            Some(Some(v))
        } else if s.finished >= spawned {
            Some(None)
        } else {
            None
        }
    });
    if scope.finish_boundary().is_some() {
        return Err(());
    }
    match waited {
        Ok(Some(v)) => Ok(v),
        _ => Err(()),
    }
}

/// `tasks.parRace(a, b)`: spawns both `() -> T` closures (borrowed `+0`
/// envs) in a child scope. The first finisher claims the win, writes its `+1`
/// result to `out_val`, and cancels the loser; the child scope is drained
/// before returning `CallStatus::Ok`. Returns `CallStatus::Cancel` if the
/// caller is interrupted or neither branch produced a value.
///
/// # Safety
/// `fn_a`/`fn_b` must be valid [`finch_abi::RtNullaryThunk`]s producing
/// `out_ops` values; envs must be null or live; `out_val` must be writable for
/// one value.
// KANI: proof_tasks_par_race_winner
#[runtime(parks)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_tasks_par_race(
    fn_a: Option<RtNullaryThunk>,
    env_a: *mut u8,
    fn_b: Option<RtNullaryThunk>,
    env_b: *mut u8,
    out_ops: *const ElemOps,
    out_val: *mut u8,
) -> u8 {
    // SAFETY: Caller guarantees `out_ops` is valid.
    // KANI: proof_tasks_par_race_winner
    let out_ops = unsafe { read_ops(out_ops, "rt_tasks_par_race") };
    // SAFETY: Caller guarantees closure validity.
    // KANI: proof_tasks_par_race_winner
    let (Some(a), Some(b)) =
        (unsafe { (Closure::capture(fn_a, env_a), Closure::capture(fn_b, env_b)) })
    else {
        return CallStatus::Cancel.as_u8();
    };
    match race(a, b, out_ops) {
        Ok(v) => {
            if out_val.is_null() {
                drop(v);
            } else {
                // SAFETY: Caller guarantees `out_val` fits one value.
                // KANI: proof_tasks_par_race_winner
                unsafe { v.move_into(out_val) };
            }
            CallStatus::Ok.as_u8()
        }
        Err(()) => CallStatus::Cancel.as_u8(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exactly_one_claim_wins() {
        let w = AtomicBool::new(false);
        assert!(race_claim(&w));
        assert!(!race_claim(&w));
    }
}
