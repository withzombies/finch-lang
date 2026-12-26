//! The running case of a test program: its failures and its early end.
//!
//! The harness runs one case at a time, in a cancellation boundary of its
//! own. A task belongs to the case if it or a task above it began inside. A
//! failure that ends the case cancels the boundary, so the case leaves on the
//! path of any other cancellation, with every cleanup.

use std::io::Write as _;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard};

use finch_abi::test_case::Verdict;
use finch_abi::{BufferHeader, CallStatus, ObjHeader};

use crate::batteries::input::{Input, buffer_export};
use crate::collections::string::{string_as_str, string_from_str};
use crate::core_io::{decode_diag_str, format_trap_message};
use crate::sched::current_task;
use crate::scope::scope::Scope;

struct Case {
    /// Unlike an index, no two cases of a process share it. Zero means none.
    number: u64,
    boundary: Arc<Scope>,
    failures: usize,
    /// It has been cancelled.
    ending: bool,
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

/// Start a case. The harness has recorded that it did.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_begin(_index: i64) {
    let boundary = Scope::begin(None);
    let mut cases = cases();
    cases.begun += 1;
    let number = cases.begun;
    cases.current = Some(Case {
        number,
        boundary,
        failures: 0,
        ending: false,
    });
    drop(cases);
    enter(number);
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
    let failures = cases().current.take().map_or(0, |case| case.failures);
    let verdict = if outer.is_some() {
        Verdict::Interrupted
    } else if failures > 0 {
        Verdict::Failed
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
}

/// Why a failure cannot end a test.
#[derive(Debug, PartialEq, Eq)]
enum Elsewhere {
    /// No test is running.
    Program,
    /// The task began before the case or outside of it.
    ForeignTask,
}

/// Note one failure of the running case and cancel the case.
fn end_case(text: &str) -> Result<(), Elsewhere> {
    let boundary = {
        let mut cases = cases();
        let case = cases.current.as_mut().ok_or(Elsewhere::Program)?;
        // Under the lock, so that two failures do not mix.
        case.note(text);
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
    let _ = writeln!(std::io::stderr(), "{message}");
    std::process::abort();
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
    or_stop(note(&format!("{file}:{line}: {text}")), || {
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
    or_stop(end_case(&format!("{file}:{line}: {text}")), || {
        format_trap_message("assertion", text, file, line)
    });
    CallStatus::Cancel.as_u8()
}

/// `testing.fail`. It names the line of the program that led here.
///
/// # Safety
/// `text` is a live Finch string or null.
// KANI: proof_string_utf8_validation_and_slice_bounds
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_test_fail(text: *const ObjHeader) -> i64 {
    // SAFETY: The caller supplies a live string.
    // KANI: proof_string_utf8_validation_and_slice_bounds
    let text = unsafe { string_as_str(text.cast()) };
    let place = crate::sched::traps::caller()
        .map(|caller| crate::sched::traps::outside(caller).place())
        .unwrap_or_default();
    let named = if place.is_empty() {
        text.to_owned()
    } else {
        format!("{place}: {text}")
    };
    or_stop(end_case(&named), || format!("finch runtime trap: {named}"));
    // A suspended call answers like this after a cancellation.
    -1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The only test that touches the running case of this process.
    #[test]
    fn a_failure_counts_wherever_it_happens_but_only_the_case_can_end_itself() {
        assert_eq!(end_case("no case"), Err(Elsewhere::Program));
        assert_eq!(note("no case"), Err(Elsewhere::Program));

        // This thread runs no Finch task, so nothing here belongs to a case.
        rt_test_case_begin(0);
        assert_eq!(end_case("from outside"), Err(Elsewhere::ForeignTask));
        assert!(!is_ending());
        assert_eq!(note("one more"), Ok(()));
        for _ in 2..MOST_FAILURES {
            assert!(!is_ending());
            assert_eq!(note("in a loop"), Ok(()));
        }
        assert!(is_ending());
        // A test that returned all the same has still failed.
        assert_eq!(rt_test_case_end(1), Verdict::Failed as i64);

        rt_test_case_begin(1);
        assert!(!is_ending());
        assert_eq!(rt_test_case_end(1), Verdict::Passed as i64);
        rt_test_case_begin(2);
        assert_eq!(rt_test_case_end(0), Verdict::Failed as i64);
        assert_eq!(note("after the last case"), Err(Elsewhere::Program));
    }
}
