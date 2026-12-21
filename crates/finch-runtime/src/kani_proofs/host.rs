//! Model the four external C callees. The SDK argument, callback, status and
//! token handling run unchanged. Native tests race the real job registry.
use crate::{
    request::{Service, cancel_if_revoked},
    test_host as host,
};
use std::{cell::Cell, io::ErrorKind};

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(
    kani,
    kani::stub(crate::host::rt_cancel_is_requested, host::rt_cancel_is_requested)
)]
#[cfg_attr(not(kani), test)]
fn proof_current_task_cancellation() {
    #[cfg(kani)]
    let inputs = [kani::any::<u8>()];
    #[cfg(not(kani))]
    let inputs = [0, 1, 2, 255];
    for flag in inputs {
        host::CURRENT_TASK.set(None);
        host::CANCELLED.set(flag);
        let stopped = crate::is_cancelled();
        assert!(
            host::CURRENT_TASK.get() == Some(true),
            "query the current task with a null selector"
        );
        assert!(stopped == (flag > 0), "preserve the host cancellation flag");
        #[cfg(kani)]
        {
            kani::cover!(!stopped);
            kani::cover!(flag == 1 && stopped);
            kani::cover!(flag == 255 && stopped);
        }
    }
}

thread_local! {
    static FIRED: Cell<Option<u64>> = const { Cell::new(None) };
}

extern "C" fn record(key: u64) {
    FIRED.set(Some(key));
}

#[cfg_attr(kani, kani::proof)]
#[cfg_attr(kani, kani::unwind(5))]
#[cfg_attr(kani, kani::stub(crate::host::timer, host::rt_rust_timer_after))]
#[cfg_attr(
    kani,
    kani::stub(crate::host::cancel_timer, host::rt_rust_timer_cancel)
)]
#[cfg_attr(kani, kani::stub(crate::host::submit, host::rt_rust_submit))]
#[cfg_attr(not(kani), test)]
fn proof_host_registration() {
    #[cfg(kani)]
    check_registration(
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
        kani::any(),
    );
    #[cfg(not(kani))]
    for timer in [None, Some(1), Some(u64::MAX)] {
        for status in [-1, 0, 1] {
            for token in [0, u64::MAX] {
                for revoked in [false, true] {
                    check_registration(timer, 7, token, status, revoked);
                }
            }
        }
    }
}

fn check_registration(timer: Option<u64>, key: u64, token: u64, status: i32, revoked: bool) {
    host::STATUS.set(status);
    host::TOKEN.set(token);
    host::TIMER.set(None);
    host::STOPS.set(0);
    host::STOPPED.set(None);
    host::SUBMITTED.set(None);
    FIRED.set(None);

    let service = timer.map_or(Service::Pool, Service::Timer);
    let outcome = service.register(key, record).map_err(|err| err.kind());
    assert!(
        host::TIMER.get() == timer.map(|nanos| (nanos, key)),
        "forward the full timer duration and callback key"
    );
    assert!(
        host::SUBMITTED.get() == timer.is_none().then_some(key),
        "submit only pool work with its callback key"
    );

    let accepted = if timer.is_some() {
        token != 0
    } else {
        status == 0
    };
    assert!(
        outcome.is_ok() == accepted,
        "a zero timer token or nonzero pool status refuses the request"
    );
    let early = FIRED.get().is_some();
    if let Ok(id) = outcome {
        assert!(
            id.map(|value| value.get()) == timer.map(|_| token),
            "only a timer owns its exact host token"
        );
        // The host can invoke the callback before returning. Otherwise a
        // queued notification can race cancellation, even after disarm.
        let queued = host::next();
        if !revoked && let Some((key, call)) = queued {
            call(key);
        }
        cancel_if_revoked(id, revoked && !early);
        if revoked && let Some((key, call)) = queued {
            call(key);
        }
    } else {
        assert!(
            (outcome == Err(ErrorKind::WouldBlock)) == (timer.is_none() && status == 1),
            "only queue saturation signals WouldBlock"
        );
        assert!(
            matches!(outcome, Err(ErrorKind::WouldBlock | ErrorKind::Other)),
            "unavailable host returns an ordinary error"
        );
    }
    assert!(
        FIRED.get() == accepted.then_some(key),
        "deliver only accepted callback keys"
    );
    let should_cancel = timer.is_some() && token != 0 && revoked && !early;
    assert!(
        host::STOPPED.get() == should_cancel.then_some(token),
        "cancel only a reclaimed timer by its host token"
    );
    assert!(
        host::STOPS.get() == u8::from(should_cancel),
        "disarm a reclaimed timer exactly once"
    );
    #[cfg(kani)]
    {
        kani::cover!(timer == Some(1) && early && host::STOPS.get() == 0);
        kani::cover!(timer == Some(u64::MAX) && token == u64::MAX && token != key && should_cancel);
        kani::cover!(timer == Some(2) && accepted && !revoked && host::STOPPED.get().is_none());
        kani::cover!(timer.is_some() && token == 0 && outcome.is_err());
        kani::cover!(timer.is_none() && status == 0 && outcome.is_ok());
        kani::cover!(timer.is_none() && status == 1 && outcome == Err(ErrorKind::WouldBlock));
        kani::cover!(timer.is_none() && status == -1 && outcome == Err(ErrorKind::Other));
    }
}
