//! The running case of a test program: its failures and its early end.
//!
//! The harness runs one case at a time, in a cancellation boundary of its
//! own. A task belongs to the case if it or a task above it began inside. A
//! failure that ends the case cancels the boundary, so the case leaves on the
//! path of any other cancellation, with every cleanup.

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
use crate::scope::scope::Scope;
use crate::sync::bridge::{Clock as _, RuntimeClock, TimerHandle};
use crate::test_log;

struct Case {
    /// Unlike an index, no two cases of a process share it. Zero means none.
    number: u64,
    boundary: Arc<Scope>,
    failures: usize,
    skipped: bool,
    /// It has been cancelled.
    ending: bool,
    timer: Option<TimerHandle>,
}

/// A failed check in a loop must not fill the disk.
const MOST_FAILURES: usize = 20;

impl Case {
    fn note(&mut self, text: &str) {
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
        if !self.skipped {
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
        skipped: false,
        ending: false,
        timer: None,
    });
    drop(cases);
    enter(number);
    let timer = limit(number, u64::try_from(limit_ms).unwrap_or(0));
    if let Some(case) = self::cases().current.as_mut() {
        case.timer = timer;
    }
}

/// Wait for everything that the case started and judge it. `completed` tells
/// whether the test returned.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_end(completed: u8) -> i64 {
    let boundary = cases()
        .current
        .as_ref()
        .map(|case| Arc::clone(&case.boundary));
    // A child can still fail while the boundary drains.
    let outer = boundary.and_then(|boundary| boundary.finish_boundary());
    enter(0);
    let case = cases().current.take();
    let (failures, skipped, timer) = case.map_or((0, false, None), |case| {
        (case.failures, case.skipped, case.timer)
    });
    if let Some(timer) = timer {
        RuntimeClock.cancel_timer(timer);
    }
    let verdict = if outer.is_some() {
        Verdict::Interrupted
    } else if failures > 0 {
        Verdict::Failed
    } else if skipped {
        Verdict::Skipped
    } else if completed == 0 {
        // No failure asked for this. Never report it as a success.
        print_failure("the test was cancelled");
        Verdict::Failed
    } else {
        Verdict::Passed
    };
    verdict as i64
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
            "finch runtime trap: this task does not belong to the test, so it cannot end it".into()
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
