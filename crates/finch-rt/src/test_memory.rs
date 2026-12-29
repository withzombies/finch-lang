//! How much memory a test takes. `@Test(memory: .mib(64))` limits it, and
//! `finch mutate` stops a changed program that takes too much.
//!
//! Both read the most that the process ever had resident. That covers objects,
//! buffers, stacks and what native code took. Nothing is counted during the
//! program, so a test without a limit pays nothing.
//!
//! The runner gives each test a process of its own. What was there before the
//! test is not the test's. Later tries of the same process find what earlier ones
//! freed, but not always where they need it. So the most of several tries is more
//! than the largest of them needs. It proves that none took too much, and nothing
//! else. A try that is above the limit after others ends the process without a
//! judgement, and the runner makes it again as the first one of the next process.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use finch_abi::test_case::{RecordKind, memory_text, used_memory_text};

use crate::sched::callers::Way;
use crate::sched::worker::YIELD_HOOK;
use crate::{test_case, test_draws, test_log, trap};

/// How often the watcher looks.
const PAUSE: Duration = Duration::from_millis(10);

/// A running loop looks at least this often whether it has to yield. After that
/// time nobody is there who could tell the place.
const TIME_TO_NOTICE: Duration = Duration::from_millis(200);

/// A test that has to end gets this much more for its cleanup. Then its process
/// stops, before the machine has no memory left.
const MORE_FOR_CLEANUP: u64 = 512 << 20;

/// The limit of the running case or try.
struct Limit {
    bytes: u64,
    /// It holds for one try and not for a whole test.
    is_each: bool,
    /// Other tries came before in this process.
    is_later: bool,
    /// When the watcher saw that it is not enough.
    passed: Option<Instant>,
    is_reported: bool,
}

struct State {
    /// What the process had before the test, or before its first try.
    before: u64,
    limit: Option<Limit>,
}

static STATE: Mutex<State> = Mutex::new(State {
    before: 0,
    limit: None,
});

/// The next task that yields should tell where it is.
static ASKS_FOR_PLACE: AtomicBool = AtomicBool::new(false);

fn state() -> MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    fn used(&self) -> u64 {
        most_memory().saturating_sub(self.before)
    }

    /// What to report if the limit is not enough and nobody has said so yet.
    fn report(&mut self) -> Option<String> {
        let used = self.used();
        let limit = self.limit.as_mut()?;
        if used <= limit.bytes || limit.is_reported {
            return None;
        }
        limit.is_reported = true;
        test_log::record(RecordKind::TooMuchMemory, "");
        ASKS_FOR_PLACE.store(false, Ordering::Relaxed);
        Some(too_much(used, limit))
    }
}

fn too_much(used: u64, limit: &Limit) -> String {
    let who = if limit.is_each { "one try" } else { "the test" };
    format!(
        "{who} used {}, more than its limit of {}",
        used_memory_text(used),
        memory_text(limit.bytes)
    )
}

/// Limit the case or the try that begins next. The harness calls this only for
/// a test with `memory:`.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_memory_limit(bytes: i64, is_each: bool) {
    let is_later = is_each && test_draws::has_begun();
    // `finch mutate` makes all tries in one process. There only the first one can
    // be judged.
    let holds = !is_later || test_draws::has_plan();
    let bytes = u64::try_from(bytes).ok().filter(|_| holds);
    limit(bytes, is_each, is_later);
}

/// Limit the try that begins next, unless the test itself allows even less.
pub(crate) fn limit_try(bytes: u64, is_later: bool) {
    let own = state().limit.as_ref().map(|limit| limit.bytes);
    limit(
        Some(own.map_or(bytes, |own| own.min(bytes))),
        true,
        is_later,
    );
}

fn limit(bytes: Option<u64>, is_each: bool, is_later: bool) {
    static WATCHER: OnceLock<()> = OnceLock::new();
    let mut state = state();
    if !is_later {
        state.before = most_memory();
    }
    state.limit = bytes.map(|bytes| Limit {
        bytes,
        is_each,
        is_later,
        passed: None,
        is_reported: false,
    });
    drop(state);
    WATCHER.get_or_init(|| {
        let _ = YIELD_HOOK.set(tell_place);
        // Without the watcher the check at the end is left.
        watch(check);
    });
}

/// Call `check` again and again, in a thread of its own.
pub(crate) fn watch(mut check: impl FnMut() + Send + 'static) {
    let watch = move || {
        loop {
            check();
            std::thread::sleep(PAUSE);
        }
    };
    let _ = std::thread::Builder::new().spawn(watch);
}

/// What the watcher does. A busy task can tell the place, so it gets some time
/// to come by. If none does, the test ends without a place.
fn check() {
    let mut state = state();
    let used = state.used();
    let Some(limit) = state.limit.as_mut().filter(|limit| used > limit.bytes) else {
        return;
    };
    if used - limit.bytes > MORE_FOR_CLEANUP {
        let text = too_much(used, limit);
        test_log::record(RecordKind::TooMuchMemory, "");
        // The process ends with the lock, so no other report can follow.
        trap::stop(&text);
    }
    let Some(passed) = limit.passed else {
        limit.passed = Some(Instant::now());
        ASKS_FOR_PLACE.store(true, Ordering::Relaxed);
        return;
    };
    if passed.elapsed() < TIME_TO_NOTICE && !limit.is_later {
        return;
    }
    if let Some(text) = state.report() {
        // Still under the lock, or the case could end before it hears this.
        test_case::end_from_outside(&text);
    }
}

/// End the test from a task of it that yields.
fn tell_place() {
    if !ASKS_FOR_PLACE.load(Ordering::Relaxed) || !test_case::owns_current_task() {
        return;
    }
    let report = state().report();
    if let Some(text) = report {
        let Way { place, above } = Way::here(false);
        let place = place.map_or(String::new(), |place| format!("{place}: "));
        test_case::end_with_failure(&format!("{place}{text}{above}"));
    }
}

/// The case or the try has ended. Returns what to report if it took too much and
/// the watcher was too slow to see that.
pub(crate) fn end_case() -> Option<String> {
    let mut state = state();
    let report = state.limit.is_some().then(|| state.report()).flatten();
    state.limit = None;
    report
}

/// The most memory that the process had at one time, in bytes. Zero if the
/// system does not say.
#[cfg(target_os = "macos")]
pub(crate) fn most_memory() -> u64 {
    use nix::sys::resource::{UsageWho, getrusage};
    let usage = getrusage(UsageWho::RUSAGE_SELF);
    usage.map_or(0, |usage| u64::try_from(usage.max_rss()).unwrap_or(0))
}

/// `getrusage` also counts what the runner had when it started this process.
#[cfg(not(target_os = "macos"))]
pub(crate) fn most_memory() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let mut lines = status.lines();
    lines
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
        .map_or(0, |kib| kib.saturating_mul(1024))
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg_attr(miri, ignore)] // Miri has no getrusage.
    fn the_system_tells_the_memory_of_a_process() {
        let before = super::most_memory();
        assert!(before > 0);
        let filled = std::hint::black_box(vec![1_u8; 64 << 20]);
        assert!(super::most_memory() >= before.max(filled.len() as u64));
    }
}
