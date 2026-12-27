//! Scoped process signal subscriptions.
//!
//! The OS callback only touches lock-free atomics on supported 64-bit targets.
//! Every runtime poller checks the pending bit between reactor turns. All
//! locking, cancellation and task wakeups occur outside the signal handler.
//! Generation snapshots prevent an old pending notification from cancelling
//! a listener created after its signal arrived.

use crate::batteries::input::Flag;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use super::Cancellation;
use crate::sched::OsPoller;

const LIMIT: usize = 32;
static GENERATIONS: [AtomicU64; LIMIT] = [const { AtomicU64::new(0) }; LIMIT];
static PENDING: AtomicBool = AtomicBool::new(false);
static SUBSCRIBED: AtomicBool = AtomicBool::new(false);

/// Only process signals need a periodic check. Other sources, including
/// Finch and Rust timers, register a wake directly with the OS reactor.
pub(crate) struct SignalWatch(Weak<OsPoller>);

impl SignalWatch {
    pub(crate) fn attach(poller: &Arc<OsPoller>) -> Self {
        let watch = Self(Arc::downgrade(poller));
        registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pollers
            .push(watch.0.clone());
        watch
    }

    pub(crate) fn timeout(&self) -> Option<Duration> {
        SUBSCRIBED
            .load(Ordering::Acquire)
            .then_some(Duration::from_millis(50))
    }
}

impl Drop for SignalWatch {
    fn drop(&mut self) {
        registry()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pollers
            .retain(|poller| !poller.ptr_eq(&self.0));
    }
}

#[cfg(any(test, not(any(miri, kani))))]
extern "C" fn notify(code: i32) {
    if let Some(counter) = GENERATIONS.get(code as usize) {
        counter.fetch_add(1, Ordering::SeqCst);
        PENDING.store(true, Ordering::Release);
    }
}

/// One subscription may receive many signals, but has a single first event.
pub(crate) fn should_cancel(
    mask: u32,
    code: usize,
    previous: u64,
    current: u64,
    fired: bool,
) -> bool {
    !fired && code > 0 && code < LIMIT && (mask & (1_u32 << code) != 0) && previous != current
}

struct Listener {
    mask: u32,
    registered: [u64; LIMIT],
    fired: bool,
    token: Cancellation,
}

impl Listener {
    fn deliver(&mut self) {
        if !self.fired
            && GENERATIONS.iter().enumerate().any(|(code, epoch)| {
                should_cancel(
                    self.mask,
                    code,
                    self.registered[code],
                    epoch.load(Ordering::SeqCst),
                    self.fired,
                )
            })
        {
            self.fired = true;
            self.token.cancel();
        }
    }
}

#[cfg(not(any(miri, kani)))]
mod os {
    use nix::sys::signal::{self, SaFlags, SigAction, SigHandler, SigSet, Signal};

    pub(super) struct Installed {
        signal: Signal,
        previous: SigAction,
    }

    impl Installed {
        pub(super) fn install(code: i32) -> Result<Self, i32> {
            let signal = Signal::try_from(code).map_err(|e| e as i32)?;
            // Restrict the API to ordinary asynchronous notifications. Do not
            // intercept synchronous faults, process stops or SIGCHLD.
            if !matches!(
                signal,
                Signal::SIGINT
                    | Signal::SIGTERM
                    | Signal::SIGHUP
                    | Signal::SIGQUIT
                    | Signal::SIGUSR1
                    | Signal::SIGUSR2
                    | Signal::SIGPIPE
                    | Signal::SIGALRM
            ) {
                return Err(libc::EINVAL);
            }
            Self::replace(signal, SigHandler::Handler(super::notify))
        }

        pub(super) fn ignore_pipe() -> Result<Self, i32> {
            Self::replace(Signal::SIGPIPE, SigHandler::SigIgn)
        }

        fn replace(signal: Signal, handler: SigHandler) -> Result<Self, i32> {
            let action = SigAction::new(handler, SaFlags::SA_RESTART, SigSet::empty());
            // SAFETY: Only used with SIG_IGN or the static C signal handler
            // that touches lock-free atomics. Startup precedes every worker,
            // and later subscriptions are serialized by the registry mutex.
            // KANI: proof_signal_subscription
            let previous = unsafe { signal::sigaction(signal, &action) }.map_err(|e| e as i32)?;
            Ok(Self { signal, previous })
        }
    }

    impl Drop for Installed {
        fn drop(&mut self) {
            // SAFETY: This is the exact previous action returned by the OS
            // for this signal. No concurrent Finch registration can race it.
            // KANI: proof_signal_subscription
            let _ = unsafe { signal::sigaction(self.signal, &self.previous) };
        }
    }
}

#[cfg(any(miri, kani))]
mod os {
    pub(super) struct Installed;
    impl Installed {
        pub(super) fn install(_code: i32) -> Result<Self, i32> {
            Err(libc::ENOSYS)
        }
    }
}

/// Generated C main bypasses Rust's standard startup code. A child closing
/// stdin must produce EPIPE for the writer even if SIGPIPE was inherited with
/// its default action. Scope the override to a standalone Finch invocation.
/// Explicit listeners can still override it, and `process` resets it for
/// children so ordinary shell pipelines keep their usual behavior.
#[cfg(not(any(miri, kani)))]
pub(crate) fn ignore_broken_pipe() -> Result<impl Drop, i32> {
    os::Installed::ignore_pipe()
}

#[derive(Default)]
struct Registry {
    next: i64,
    listeners: BTreeMap<i64, Listener>,
    handlers: BTreeMap<i32, os::Installed>,
    // A process can host more than one runtime. No subscription should
    // keep a runtime alive, including during shutdown of a foreign host.
    pollers: Vec<Weak<OsPoller>>,
}

impl Registry {
    fn register(&mut self, mask: i64, token: Cancellation) -> Result<i64, i32> {
        let mask = u32::try_from(mask).map_err(|_| libc::EINVAL)?;
        if mask == 0 || mask & 1 != 0 {
            return Err(libc::EINVAL);
        }
        let id = self.next.checked_add(1).ok_or(libc::EOVERFLOW)?;
        // Keep fresh handlers separate. A partial failure drops only this
        // attempt's installations, preserving existing subscribers.
        let mut new_handlers = BTreeMap::new();
        for code in 1..LIMIT as i32 {
            if mask & (1_u32 << code) != 0 && !self.handlers.contains_key(&code) {
                new_handlers.insert(code, os::Installed::install(code)?);
            }
        }
        self.handlers.append(&mut new_handlers);
        let registered = std::array::from_fn(|i| GENERATIONS[i].load(Ordering::SeqCst));
        self.listeners.insert(
            id,
            Listener {
                mask,
                registered,
                fired: false,
                token,
            },
        );
        self.next = id;
        if self.listeners.len() == 1 {
            // A reactor attaches under this lock before reading SUBSCRIBED.
            // If it already chose an indefinite wait, interrupt that wait.
            // This runs on the registering thread, never in the OS callback.
            SUBSCRIBED.store(true, Ordering::Release);
            for poller in self.pollers.iter().filter_map(Weak::upgrade) {
                poller.wake();
            }
        }
        Ok(id)
    }

    fn unregister(&mut self, id: i64) -> bool {
        let Some(mut listener) = self.listeners.remove(&id) else {
            return false;
        };
        if self.listeners.is_empty() {
            SUBSCRIBED.store(false, Ordering::Release);
        }
        let active = self.listeners.values().fold(0, |mask, v| mask | v.mask);
        self.handlers
            .retain(|&code, _| active & (1_u32 << code) != 0);
        // A signal may have arrived just before the body returned and not
        // yet reached the event loop. Honour it before releasing the token.
        listener.deliver();
        true
    }
}

fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Registry::default()))
}

pub(crate) fn register(mask: i64, token: Cancellation) -> i64 {
    registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .register(mask, token)
        .unwrap_or_else(|errno| -i64::from(errno))
}

pub(crate) fn dispatch_pending() {
    if !PENDING.swap(false, Ordering::AcqRel) {
        return;
    }
    let mut registry = registry().lock().unwrap_or_else(|e| e.into_inner());
    for listener in registry.listeners.values_mut() {
        listener.deliver();
    }
}

#[builtin("process", Cleanup)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_signal_unregister(id: i64) -> Flag {
    let removed = registry()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .unregister(id);
    u8::from(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_epochs_coalesce_without_stale_delivery() {
        let slot = 2;
        let mut first = Listener {
            mask: 1 << slot,
            registered: std::array::from_fn(|i| GENERATIONS[i].load(Ordering::SeqCst)),
            fired: false,
            token: Cancellation::new(),
        };
        notify(slot);
        let mut later = Listener {
            mask: first.mask,
            registered: std::array::from_fn(|i| GENERATIONS[i].load(Ordering::SeqCst)),
            fired: false,
            token: Cancellation::new(),
        };
        first.deliver();
        later.deliver();
        assert!(first.token.is_cancelled());
        assert!(!later.token.is_cancelled());
        notify(slot);
        notify(slot);
        first.deliver();
        later.deliver();
        assert!(first.fired && later.fired);
        assert!(later.token.is_cancelled());
    }
}
