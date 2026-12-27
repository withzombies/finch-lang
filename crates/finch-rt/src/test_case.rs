//! The running case of a test program: its failures and its early end.
//!
//! The harness runs one case at a time, in a cancellation boundary of its
//! own. A task belongs to the case if it or a task above it began inside. A
//! failure that ends the case cancels the boundary, so the case leaves on the
//! path of any other cancellation, with every cleanup. Then the actions of
//! `testing.afterwards` run, each in a boundary of its own.

use std::io::Write as _;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use finch_abi::test_case::{RecordKind, Verdict, limit_text};
use finch_abi::{BufferHeader, CallStatus, ObjHeader};

use crate::batteries::input::{Input, buffer_export};
use crate::collections::string::{string_as_str, string_from_str};
use crate::core_io::{decode_diag_str, format_trap_message};
use crate::sched::callers::Way;
use crate::sched::current_task;
use crate::scope::claim::{ClosureEntry, Compiled};
use crate::scope::scope::Scope;
use crate::sync::bridge::{Clock as _, Interruption, RuntimeClock, TimerHandle};
use crate::test_log;

struct Case {
    /// Unlike an index, no two cases of a process share it. Zero means none.
    number: u64,
    /// What a failure ends now: the test itself or one of its actions.
    boundary: Arc<Scope>,
    /// Failures since that began.
    failures: usize,
    failed: bool,
    skipped: bool,
    /// It has been cancelled.
    ending: bool,
    timer: Option<TimerHandle>,
    /// The test itself has ended, and its actions run.
    is_over: bool,
    /// What `testing.afterwards` asked for. The last one runs first.
    afterwards: Vec<Compiled>,
}

/// A failed check in a loop must not fill the disk.
const MOST_FAILURES: usize = 20;

impl Case {
    fn note(&mut self, text: &str) {
        self.failed = true;
        self.failures += 1;
        if self.failures <= MOST_FAILURES {
            print_failure(text);
        }
        if self.failures == MOST_FAILURES {
            print_failure(&format!(
                "{MOST_FAILURES} checks failed, so the test ends here"
            ));
        }
    }

    /// Only the first reason counts.
    fn skip(&mut self, why: &str) {
        if self.is_over {
            self.note(&format!("the test has already run: {why}"));
        } else if !self.skipped {
            self.skipped = true;
            test_log::record(RecordKind::Skipped, why);
        }
    }

    fn end(&mut self) -> Arc<Scope> {
        self.ending = true;
        Arc::clone(&self.boundary)
    }
}

fn cancel(boundary: &Scope) {
    boundary.cancel();
    boundary.notify_owner_targeted();
}

struct Cases {
    begun: u64,
    current: Option<Case>,
}

static CASES: Mutex<Cases> = Mutex::new(Cases {
    begun: 0,
    current: None,
});

fn cases() -> MutexGuard<'static, Cases> {
    CASES.lock().unwrap_or_else(|e| e.into_inner())
}

/// The case that the current task belongs to. Its children inherit it.
pub(crate) fn of_current_task() -> u64 {
    current_task().map_or(0, |task| task.test_case.load(Ordering::Relaxed))
}

fn enter(case: u64) {
    if let Some(task) = current_task() {
        task.test_case.store(case, Ordering::Relaxed);
    }
}

/// Whether a failed check has ended the current case.
pub(crate) fn is_ending() -> bool {
    let cases = cases();
    let current = cases.current.as_ref();
    current.is_some_and(|case| case.ending)
}

/// End the case `number` if it still runs. A case that has ended already is
/// stuck in its cleanup, and only the runner can stop that.
fn expire(number: u64, limit_ms: u64) {
    let boundary = {
        let mut cases = cases();
        let Some(case) = cases.current.as_mut().filter(|case| case.number == number) else {
            return;
        };
        case.note(&format!(
            "the test took longer than its limit of {}",
            limit_text(limit_ms)
        ));
        case.end()
    };
    cancel(&boundary);
}

/// Call `expire` later. Zero means no limit.
fn limit(number: u64, limit_ms: u64) -> Option<TimerHandle> {
    let wait = limit_ms.checked_mul(1_000_000).filter(|wait| *wait > 0)?;
    let at = RuntimeClock.now_ns().saturating_add(wait);
    Some(RuntimeClock.schedule_timer(at, Box::new(move || expire(number, limit_ms))))
}

/// Start a case. The harness has recorded that it did.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_begin(limit_ms: i64) {
    let boundary = Scope::begin(None);
    let mut cases = cases();
    cases.begun += 1;
    let number = cases.begun;
    cases.current = Some(Case {
        number,
        boundary,
        failures: 0,
        failed: false,
        skipped: false,
        ending: false,
        timer: None,
        is_over: false,
        afterwards: Vec::new(),
    });
    drop(cases);
    enter(number);
    let timer = limit(number, u64::try_from(limit_ms).unwrap_or(0));
    if let Some(case) = self::cases().current.as_mut() {
        case.timer = timer;
    }
}

/// Wait for everything that the case started, run what it left for the end and
/// judge it. `completed` tells whether the test returned.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_end(completed: u8) -> i64 {
    let boundary = cases()
        .current
        .as_ref()
        .map(|case| Arc::clone(&case.boundary));
    // A child can still fail while the boundary drains.
    let mut outer = boundary.and_then(|boundary| boundary.finish_boundary());
    if let Some(case) = cases().current.as_mut() {
        if completed == 0 && outer.is_none() && !case.failed && !case.skipped {
            // No failure asked for this. Never report it as a success.
            case.note("the test was cancelled");
        }
        case.is_over = true;
    }
    while outer.is_none()
        && let Some((boundary, action)) = next_action()
    {
        outer = run_action(&boundary, action);
    }
    enter(0);
    let mut case = cases().current.take();
    // The limit covers the actions too.
    if let Some(timer) = case.as_mut().and_then(|case| case.timer.take()) {
        RuntimeClock.cancel_timer(timer);
    }
    let verdict = match &case {
        _ if outer.is_some() => Verdict::Interrupted,
        Some(case) if case.failed => Verdict::Failed,
        Some(case) if case.skipped => Verdict::Skipped,
        _ => Verdict::Passed,
    };
    verdict as i64
}

/// The last action that is left, with a new boundary that its failures end.
fn next_action() -> Option<(Arc<Scope>, Compiled)> {
    let mut cases = cases();
    let case = cases.current.as_mut()?;
    let action = case.afterwards.pop()?;
    let boundary = Scope::begin(None);
    case.boundary = Arc::clone(&boundary);
    case.failures = 0;
    case.ending = false;
    Some((boundary, action))
}

/// Run one action and everything that it starts. It may wait, and a failure in
/// it ends only this action.
fn run_action(boundary: &Arc<Scope>, action: Compiled) -> Option<Interruption> {
    boundary.spawn_unnamed(action);
    boundary.drain();
    let outer = boundary.has_outer_interruption();
    boundary.end();
    outer
}

fn print_failure(text: &str) {
    let mut lines = String::new();
    for line in text.lines() {
        lines.push_str("  ");
        lines.push_str(line);
        lines.push('\n');
    }
    let _ = std::io::stderr().lock().write_all(lines.as_bytes());
    test_log::record(RecordKind::Failed, text);
}

/// Why a failure cannot end a test.
#[derive(Debug, PartialEq, Eq)]
enum Elsewhere {
    /// No test is running.
    Program,
    /// The task began before the case or outside of it.
    ForeignTask,
}

/// Tell the running case why it ends, and cancel it.
fn end_case(why: impl FnOnce(&mut Case)) -> Result<(), Elsewhere> {
    let boundary = {
        let mut cases = cases();
        let case = cases.current.as_mut().ok_or(Elsewhere::Program)?;
        // Under the lock, so that two failures do not mix.
        why(case);
        if case.number != of_current_task() {
            return Err(Elsewhere::ForeignTask);
        }
        case.end()
    };
    cancel(&boundary);
    Ok(())
}

/// `testing.afterwards`. A cancelled task can still ask for its cleanup.
///
/// # Safety
/// As for [`Compiled::closure`].
// KANI: proof_par_result_ownership
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_test_afterwards_closure(entry: ClosureEntry, captures: *mut u8) {
    // SAFETY: The compiler passes both halves of a closure that it hands over.
    // KANI: proof_par_result_ownership
    let action = unsafe { Compiled::closure(entry, captures) };
    or_stop(keep_action(action), || {
        let why = placed("`testing.afterwards` needs a running test");
        format!("finch runtime trap: {why}")
    });
}

fn keep_action(action: Compiled) -> Result<(), Elsewhere> {
    let mut cases = cases();
    let case = cases.current.as_mut().ok_or(Elsewhere::Program)?;
    if case.number != of_current_task() {
        return Err(Elsewhere::ForeignTask);
    }
    case.afterwards.push(action);
    Ok(())
}

/// Note one failure and go on, unless there were too many.
fn note(text: &str) -> Result<(), Elsewhere> {
    let boundary = {
        let mut cases = cases();
        let case = cases.current.as_mut().ok_or(Elsewhere::Program)?;
        case.note(text);
        (case.failures == MOST_FAILURES).then(|| case.end())
    };
    if let Some(boundary) = boundary {
        cancel(&boundary);
    }
    Ok(())
}

/// Stop the program where a failure cannot end the test.
fn or_stop(ended: Result<(), Elsewhere>, message: impl FnOnce() -> String) {
    let message = match ended {
        Ok(()) => return,
        Err(Elsewhere::Program) => message(),
        Err(Elsewhere::ForeignTask) => {
            "finch runtime trap: this task does not belong to the running test".into()
        }
    };
    crate::trap::stop(&message);
}

/// A failed `#expect`, or a test that returned an error.
///
/// # Safety
/// As for [`rt_test_require`].
// KANI: proof_core_io_decode_diag_str_null_and_bounds
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_test_note(
    text: *const BufferHeader,
    file: *const u8,
    file_len: usize,
    line: u32,
) {
    // SAFETY: The compiler passes a live string and a static path.
    // KANI: proof_core_io_decode_diag_str_null_and_bounds, proof_string_utf8_validation_and_slice_bounds
    let (text, file) = unsafe { (string_as_str(text), decode_diag_str(file, file_len)) };
    let way = Way::here(true).above;
    or_stop(note(&format!("{file}:{line}: {text}{way}")), || {
        format_trap_message("assertion", text, file, line)
    });
}

buffer_export! {
    /// Both sides of a comparison that did not hold, one below the other.
    fn rt_test_comparison(label: input, relation: input, actual: input, expected: input, are_texts: u8)
        -> *mut ObjHeader => comparison;
}

fn comparison(
    label: Input<'_>,
    relation: Input<'_>,
    actual: Input<'_>,
    expected: Input<'_>,
    are_texts: u8,
) -> *mut ObjHeader {
    let [label, relation, actual, expected] =
        [label, relation, actual, expected].map(|input| input.text().unwrap_or_default());
    let lines = finch_text::comparison(label, relation, actual, expected, are_texts != 0);
    string_from_str(&lines).cast()
}

/// A failed `#require`. The caller leaves like a cancelled task.
///
/// # Safety
/// `text` is a live Finch string or null. If `file_len > 0`, `file` is valid
/// for that many readable bytes.
// KANI: proof_core_io_decode_diag_str_null_and_bounds
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_test_require(
    text: *const BufferHeader,
    file: *const u8,
    file_len: usize,
    line: u32,
) -> u8 {
    // SAFETY: The compiler passes a live string and a static path.
    // KANI: proof_core_io_decode_diag_str_null_and_bounds, proof_string_utf8_validation_and_slice_bounds
    let (text, file) = unsafe { (string_as_str(text), decode_diag_str(file, file_len)) };
    let way = Way::here(true).above;
    or_stop(
        end_case(|case| case.note(&format!("{file}:{line}: {text}{way}"))),
        || format_trap_message("assertion", text, file, line),
    );
    CallStatus::Cancel.as_u8()
}

/// A call of the module `testing`, with its place and the way to it.
fn placed(text: &str) -> String {
    let Way { place, above } = Way::here(false);
    match place.filter(|place| !place.is_empty()) {
        Some(place) => format!("{place}: {text}{above}"),
        None => text.to_owned(),
    }
}

/// A suspended call answers like this after a cancellation.
const CANCELLED: i64 = -1;

buffer_export! {
    /// `testing.fail`.
    fn rt_test_fail(why: input) -> i64 => fail;
}
buffer_export! {
    /// `testing.skip`.
    fn rt_test_skip(why: input) -> i64 => skip;
}

fn fail(why: Input<'_>) -> i64 {
    let why = placed(why.text().unwrap_or_default());
    or_stop(end_case(|case| case.note(&why)), || {
        format!("finch runtime trap: {why}")
    });
    CANCELLED
}

/// A failure of the case counts more, before or after this.
fn skip(why: Input<'_>) -> i64 {
    let why = why.text().unwrap_or_default();
    or_stop(end_case(|case| case.skip(why)), || {
        format!("finch runtime trap: {}", placed(why))
    });
    CANCELLED
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::{rt_alloc_obj, rt_rc_dec};
    use finch_abi::{TypeDesc, TypeFlags};
    use std::sync::atomic::AtomicUsize;

    static RAN: Mutex<Vec<&str>> = Mutex::new(Vec::new());
    static RELEASED: AtomicUsize = AtomicUsize::new(0);
    extern "C" fn count_release(_: *mut u8) {
        RELEASED.fetch_add(1, Ordering::Relaxed);
    }
    static CAPTURES: TypeDesc = TypeDesc {
        type_id: 47,
        size: 32,
        align: 16,
        payload_offset: 16,
        flags: TypeFlags::HAS_DROP,
        drop_hook: Some(count_release),
        destroy_fields: None,
        visit_strong: None,
        promote_children: None,
    };

    fn finish_action(name: &'static str, captures: *mut u8) -> u8 {
        RAN.lock().unwrap().push(name);
        // SAFETY: The entry owns the captures from its start.
        unsafe { rt_rc_dec(captures.cast()) };
        CallStatus::Ok.as_u8()
    }
    unsafe extern "C" fn first(_: *mut u8, captures: *mut u8) -> u8 {
        finish_action("first", captures)
    }
    unsafe extern "C" fn second(_: *mut u8, captures: *mut u8) -> u8 {
        assert_eq!(note("in the cleanup"), Ok(()));
        finish_action("second", captures)
    }

    fn action(entry: ClosureEntry) -> Compiled {
        // SAFETY: The entry matches its captures, and the action gets their
        // only strong reference.
        unsafe { Compiled::closure(entry, rt_alloc_obj(&raw const CAPTURES).cast()) }
    }

    fn cleanup_runs_backwards_and_owns_its_captures() {
        rt_test_case_begin(5);
        cases().current.as_mut().unwrap().afterwards = vec![action(first), action(second)];
        assert_eq!(RELEASED.load(Ordering::Relaxed), 0);
        assert_eq!(rt_test_case_end(1), Verdict::Failed as i64);
        assert_eq!(*RAN.lock().unwrap(), ["second", "first"]);
        assert_eq!(RELEASED.load(Ordering::Relaxed), 2);
        // An action that never starts releases its captures itself.
        drop(action(first));
        assert_eq!(RAN.lock().unwrap().len(), 2);
        assert_eq!(RELEASED.load(Ordering::Relaxed), 3);
    }

    /// The only test that touches the running case of this process.
    #[test]
    fn a_failure_counts_wherever_it_happens_but_only_the_case_can_end_itself() {
        assert_eq!(end_case(|_| ()), Err(Elsewhere::Program));
        assert_eq!(note("no case"), Err(Elsewhere::Program));

        // This thread runs no Finch task, so nothing here belongs to a case.
        rt_test_case_begin(0);
        assert_eq!(
            end_case(|case| case.note("from outside")),
            Err(Elsewhere::ForeignTask)
        );
        assert!(!is_ending());
        assert_eq!(note("one more"), Ok(()));
        for _ in 2..MOST_FAILURES {
            assert!(!is_ending());
            assert_eq!(note("in a loop"), Ok(()));
        }
        assert!(is_ending());
        // A test that returned all the same has still failed.
        assert_eq!(rt_test_case_end(1), Verdict::Failed as i64);

        // Zero means no limit here, since no scheduler could end the case.
        rt_test_case_begin(0);
        assert!(!is_ending());
        assert_eq!(rt_test_case_end(1), Verdict::Passed as i64);
        rt_test_case_begin(0);
        assert_eq!(rt_test_case_end(0), Verdict::Failed as i64);
        // A failure wins over a skip, and the first reason stays.
        rt_test_case_begin(0);
        assert_eq!(
            end_case(|case| case.skip("no server")),
            Err(Elsewhere::ForeignTask)
        );
        assert_eq!(rt_test_case_end(0), Verdict::Skipped as i64);
        rt_test_case_begin(0);
        assert_eq!(note("before"), Ok(()));
        assert_eq!(
            end_case(|case| case.skip("no server")),
            Err(Elsewhere::ForeignTask)
        );
        assert_eq!(rt_test_case_end(0), Verdict::Failed as i64);
        cleanup_runs_backwards_and_owns_its_captures();
        assert_eq!(note("after the last case"), Err(Elsewhere::Program));

        rt_test_case_begin(0);
        let begun = cases().begun;
        expire(begun - 1, 10);
        assert!(!is_ending(), "the limit of an earlier case");
        expire(begun, 10);
        assert!(is_ending());
        assert_eq!(rt_test_case_end(1), Verdict::Failed as i64);
    }
}
