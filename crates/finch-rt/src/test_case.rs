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

use crate::collections::string::string_as_str;
use crate::core_io::{decode_diag_str, format_trap_message};
use crate::sched::current_task;
use crate::scope::scope::Scope;

struct Case {
    /// Unlike an index, no two cases of a process share it. Zero means none.
    number: u64,
    boundary: Arc<Scope>,
    failures: usize,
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
    current.is_some_and(|case| case.failures > 0)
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
        case.failures += 1;
        // Under the lock, so that two failures do not mix.
        print_failure(text);
        if case.number != of_current_task() {
            return Err(Elsewhere::ForeignTask);
        }
        Arc::clone(&case.boundary)
    };
    boundary.cancel();
    boundary.notify_owner_targeted();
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
