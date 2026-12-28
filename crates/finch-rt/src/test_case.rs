//! The running case of a test program: its failures and its early end.
//!
//! The harness runs one case at a time, in a cancellation boundary of its
//! own. A task belongs to the case if it or a task above it began inside. A
//! failure that ends the case cancels the boundary, so the case leaves on the
//! path of any other cancellation, with every cleanup. Then the actions of
//! `testing.afterwards` run, each in a boundary of its own.
//!
//! A test that draws values has many tries. Each one is a case of its own here,
//! and [`crate::test_draws`] knows what it draws.

use std::io::Write as _;
use std::sync::{Arc, Mutex, MutexGuard};

use finch_abi::test_case::{RecordKind, Verdict, limit_text};
use finch_abi::{BufferHeader, CallStatus, ObjHeader, RtNullaryThunk};

use crate::batteries::input::{Input, NewText, buffer_export};
use crate::collections::string::{string_as_str, string_from_str};
use crate::core_io::{decode_diag_str, format_trap_message};
use crate::sched::callers::Way;
use crate::scope::claim::Compiled;
use crate::scope::origins;
use crate::scope::scope::Scope;
use crate::sync::bridge::{Clock as _, Interruption, RuntimeClock, TimerHandle};
use crate::{test_changes, test_draws, test_log, test_memory};

struct Case {
    /// Unlike an index, no two cases of a process share it. Zero means none.
    number: u64,
    /// What a failure ends now: the test itself or one of its actions.
    boundary: Arc<Scope>,
    /// Failures since that began.
    failures: usize,
    failed: bool,
    skipped: bool,
    /// It is a try whose values the test did not want.
    left_out: bool,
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

    /// Only the first reason counts. `has_drawn` tells that other values can
    /// give another answer, so only this try ends.
    fn skip(&mut self, why: &str, has_drawn: bool) {
        if self.is_over {
            self.note(&format!("the test has already run: {why}"));
        } else if !self.skipped && !self.left_out {
            let (flag, kind) = if has_drawn {
                (&mut self.left_out, RecordKind::LeftOut)
            } else {
                (&mut self.skipped, RecordKind::Skipped)
            };
            *flag = true;
            test_log::record(kind, why);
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

/// Whether a failed check has ended the current case.
pub(crate) fn is_ending() -> bool {
    let cases = cases();
    let current = cases.current.as_ref();
    current.is_some_and(|case| case.ending)
}

/// Whether the current task belongs to the case that runs.
pub(crate) fn owns_current_task() -> bool {
    let cases = cases();
    let current = cases.current.as_ref();
    current.is_some_and(|case| case.number == origins::case_of_current_task())
}

/// End the case with a failure from a thread that runs no task of it.
pub(crate) fn end_from_outside(text: &str) {
    let boundary = {
        let mut cases = cases();
        let Some(case) = cases.current.as_mut() else {
            return;
        };
        case.note(text);
        case.end()
    };
    cancel(&boundary);
}

/// End the case `number` if it still runs. A case that has ended already is
/// stuck in its cleanup, and only the runner can stop that.
fn expire(number: u64, limit: &Limit) {
    let boundary = {
        let mut cases = cases();
        let Some(case) = cases.current.as_mut().filter(|case| case.number == number) else {
            return;
        };
        test_log::record(RecordKind::Late, "");
        let length = limit_text(limit.ms);
        case.note(&if limit.is_each {
            format!("one try took longer than {length}")
        } else {
            format!("the test took longer than its limit of {length}")
        });
        case.end()
    };
    cancel(&boundary);
}

/// How long a case may take.
pub(crate) struct Limit {
    /// What is left of it. Zero means no limit.
    pub(crate) ns: u64,
    /// All of it, for the message.
    pub(crate) ms: u64,
    /// It holds for this try alone and not for all tries together.
    pub(crate) is_each: bool,
}

/// Call `expire` later.
fn schedule(number: u64, limit: Limit) -> Option<TimerHandle> {
    let wait = Some(limit.ns).filter(|wait| *wait > 0)?;
    let at = RuntimeClock.now_ns().saturating_add(wait);
    Some(RuntimeClock.schedule_timer(at, Box::new(move || expire(number, &limit))))
}

/// Start a case, or the next try of one that draws. The harness has recorded
/// that the case began. `tries` is zero for a test that does not draw.
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_begin(limit_ms: i64, tries: i64) {
    let [limit_ms, tries] = [limit_ms, tries].map(|number| u64::try_from(number).unwrap_or(0));
    test_changes::begin_case();
    let (limit, is_reported) = if tries > 0 {
        test_draws::begin_try(tries, limit_ms)
    } else {
        let limit = Limit {
            ns: limit_ms.saturating_mul(1_000_000),
            ms: limit_ms,
            is_each: false,
        };
        (limit, true)
    };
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
        left_out: false,
        ending: false,
        timer: None,
        is_over: false,
        afterwards: Vec::new(),
    });
    drop(cases);
    origins::begin_case(number, is_reported);
    let timer = schedule(number, limit);
    if let Some(case) = self::cases().current.as_mut() {
        case.timer = timer;
    }
}

/// Wait for everything that the case started, run what it left for the end and
/// judge it. `completed` tells whether the test returned.
#[runtime(parks)]
#[unsafe(no_mangle)]
pub extern "C" fn rt_test_case_end(completed: bool) -> i64 {
    let boundary = cases()
        .current
        .as_ref()
        .map(|case| Arc::clone(&case.boundary));
    // A child can still fail while the boundary drains.
    let mut outer = boundary.and_then(|boundary| boundary.finish_boundary());
    if let Some(case) = cases().current.as_mut() {
        if !completed && outer.is_none() && !case.failed && !case.skipped && !case.left_out {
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
    origins::end_case();
    // Afterwards the watcher has no case to report to.
    let too_much = test_memory::end_case();
    let mut case = cases().current.take();
    // The limit covers the actions too.
    if let Some(timer) = case.as_mut().and_then(|case| case.timer.take()) {
        RuntimeClock.cancel_timer(timer);
    }
    test_changes::end_case();
    if let (Some(case), Some(text)) = (&mut case, too_much) {
        case.note(&text);
    }
    let verdict = match &case {
        _ if outer.is_some() => Verdict::Interrupted,
        Some(case) if case.failed => Verdict::Failed,
        Some(case) if case.skipped => Verdict::Skipped,
        _ => Verdict::Passed,
    };
    let goes_on = test_draws::goes_on(verdict != Verdict::Passed);
    (if goes_on { Verdict::Again } else { verdict }) as i64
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
        if case.number != origins::case_of_current_task() {
            return Err(Elsewhere::ForeignTask);
        }
        case.end()
    };
    cancel(&boundary);
    Ok(())
}

/// End the case because a saved failure no longer fits it. The runner hears that
/// at the end, whatever else the test does until it notices.
pub(crate) fn end_unfit() {
    or_stop(end_case(|case| case.left_out = true), || {
        "finch runtime trap: only a running test can draw values".into()
    });
}

/// End the case with a failure from inside the runtime. The task goes on until
/// it notices that.
pub(crate) fn end_with_failure(text: &str) {
    or_stop(end_case(|case| case.note(text)), || {
        format!("finch runtime trap: {text}")
    });
}

/// `testing.afterwards`. A cancelled task can still ask for its cleanup.
///
/// # Safety
/// As for [`Compiled::closure`].
// KANI: proof_par_result_ownership
#[runtime(names_caller)]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn rt_test_afterwards_closure(entry: RtNullaryThunk, captures: *mut u8) {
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
    if case.number != origins::case_of_current_task() {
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

/// A failed `#expect`, or a test that returned an error. The case goes on.
/// Without a case the program stops.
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
    #[builtin("testing", Allocate)]
    fn rt_test_comparison(
        label: raw_text,
        relation: raw_text,
        actual: raw_text,
        expected: raw_text,
        are_texts: flag,
    ) -> NewText => comparison;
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

/// A failed `#require`, which cancels the case. Always answers that the task
/// is cancelled, so the caller leaves like a cancelled task.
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
    #[builtin("testing", Suspend, names_caller)]
    fn rt_test_fail(why: raw_text) -> i64 => fail;
}
buffer_export! {
    /// `testing.skip`.
    #[builtin("testing", Suspend, names_caller)]
    fn rt_test_skip(why: raw_text) -> i64 => skip;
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
    let has_drawn = test_draws::has_drawn();
    or_stop(end_case(|case| case.skip(why, has_drawn)), || {
        format!("finch runtime trap: {}", placed(why))
    });
    CANCELLED
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arc::header::{rt_alloc_obj, rt_rc_dec};
    use finch_abi::{TypeDesc, TypeFlags};
    use std::sync::atomic::{AtomicUsize, Ordering};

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

    fn action(entry: RtNullaryThunk) -> Compiled {
        // SAFETY: The entry matches its captures, and the action gets their
        // only strong reference.
        unsafe { Compiled::closure(entry, rt_alloc_obj(&raw const CAPTURES).cast()) }
    }

    fn cleanup_runs_backwards_and_owns_its_captures() {
        rt_test_case_begin(0, 0);
        cases().current.as_mut().unwrap().afterwards = vec![action(first), action(second)];
        assert_eq!(RELEASED.load(Ordering::Relaxed), 0);
        assert_eq!(rt_test_case_end(true), Verdict::Failed as i64);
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
        rt_test_case_begin(0, 0);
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
        assert_eq!(rt_test_case_end(true), Verdict::Failed as i64);

        // Zero means no limit here, since no scheduler could end the case.
        rt_test_case_begin(0, 0);
        assert!(!is_ending());
        assert_eq!(rt_test_case_end(true), Verdict::Passed as i64);
        rt_test_case_begin(0, 0);
        assert_eq!(rt_test_case_end(false), Verdict::Failed as i64);
        // A failure wins over a skip, and the first reason stays.
        rt_test_case_begin(0, 0);
        assert_eq!(
            end_case(|case| case.skip("no server", false)),
            Err(Elsewhere::ForeignTask)
        );
        assert_eq!(rt_test_case_end(false), Verdict::Skipped as i64);
        rt_test_case_begin(0, 0);
        assert_eq!(note("before"), Ok(()));
        assert_eq!(
            end_case(|case| case.skip("no server", false)),
            Err(Elsewhere::ForeignTask)
        );
        assert_eq!(rt_test_case_end(false), Verdict::Failed as i64);
        cleanup_runs_backwards_and_owns_its_captures();
        assert_eq!(note("after the last case"), Err(Elsewhere::Program));

        rt_test_case_begin(0, 0);
        let begun = cases().begun;
        let limit = Limit {
            ns: 1,
            ms: 10,
            is_each: false,
        };
        expire(begun - 1, &limit);
        assert!(!is_ending(), "the limit of an earlier case");
        expire(begun, &limit);
        assert!(is_ending());
        assert_eq!(rt_test_case_end(true), Verdict::Failed as i64);
    }
}
