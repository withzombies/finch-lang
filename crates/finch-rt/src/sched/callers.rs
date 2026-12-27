//! Name the Finch calls that led to a runtime function.
//!
//! Generated code keeps frame pointers. Each function that this walk passes
//! has a row in the table of [`finch_abi::traps`], so the walk reads only frames
//! of generated code and ends at the first other one, such as the start of a
//! task. A body on a segment of its own ends there too, and the runtime knows
//! which function waits for it. In a test, [`crate::scope::origins`] knows how
//! the parent got to the start of the task.

use finch_abi::traps::{CALL, LIBRARY_CALL, NEW_STACK, Row};

use super::segments::Waiting;
use super::traps::{Found, Line, code, find};
use crate::scope::origins;

/// The two words that generated code saves when it enters a function.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Frame {
    /// The record of the calling function.
    pub(crate) above: *const Frame,
    /// The return address in the calling function.
    pub(crate) back: usize,
}

/// Endless recursion must not make a report endless.
const DEPTH: usize = 1024;

/// The calls above one function, from the inside out.
pub(crate) struct Frames<'a> {
    rows: &'a [Row],
    /// The record of a generated function, or null at the end.
    frame: *const Frame,
    waiting: *const Waiting,
    /// The address of the frame where another task begins, or zero.
    parent: usize,
    left: usize,
}

impl<'a> Frames<'a> {
    /// # Safety
    /// `rows` describes the running program. `frame` is the live record of a
    /// function with a row, or null. `waiting` lists what this task's earlier
    /// segments wait for. All of them stay live while this is used.
    // KANI: proof_trap_caller_outside_the_library
    pub(crate) unsafe fn new(
        rows: &'a [Row],
        frame: *const Frame,
        waiting: *const Waiting,
    ) -> Self {
        Self {
            rows,
            frame,
            waiting,
            parent: 0,
            left: DEPTH,
        }
    }

    /// End below the frame at the address `parent`. The task runs on the stack
    /// of the one that started it. Zero means that it has a stack of its own.
    pub(crate) fn below(mut self, parent: usize) -> Self {
        self.parent = parent;
        self
    }

    fn is_parent(&self, frame: *const Frame) -> bool {
        self.parent != 0 && frame.addr() == self.parent
    }

    /// One frame up, across at most one change of the stack.
    fn step(&mut self) -> Option<Found<'a>> {
        // SAFETY: `new` got a live record of generated code or null. Each later
        // one belongs to a function that a row named, so it is generated code
        // too. Its caller waits for it and keeps its own record.
        // KANI: proof_trap_caller_outside_the_library
        let &Frame { above, back } = unsafe { self.frame.as_ref() }?;
        if self.is_parent(above) {
            self.frame = std::ptr::null();
            return None;
        }
        // SAFETY: `new` got the rows of the running program.
        // KANI: proof_trap_caller_outside_the_library
        let found = unsafe { find(self.rows, back, true) };
        self.frame = found.map_or(std::ptr::null(), |_| above);
        let found = found?;
        if found.site.reason == NEW_STACK {
            // SAFETY: The runtime called this code, and keeps an entry in the
            // list until it returns.
            // KANI: proof_trap_caller_outside_the_library
            let waiting = unsafe { self.waiting.as_ref() };
            self.frame = waiting.map_or(std::ptr::null(), |waiting| waiting.frame);
            self.waiting = waiting.map_or(std::ptr::null(), |waiting| waiting.earlier);
        }
        Some(found)
    }

    /// Pass on the return addresses of these calls, and tell whether there are
    /// more. It looks up only one call for each stack. A test does this at each
    /// start of a task, and most of them never go into a report.
    pub(crate) fn addresses(mut self, mut keep: impl FnMut(usize)) -> bool {
        // SAFETY: `new` got the rows of the running program.
        // KANI: proof_trap_addresses_of_a_start
        let code = unsafe { code(self.rows) };
        let mut last = 0;
        while self.left > 0 {
            // SAFETY: `new` got a live record of generated code or null. Each
            // later one belongs to a function that returns into `code`, so it is
            // generated too, or it waits for a body on another stack.
            // KANI: proof_trap_addresses_of_a_start
            let Some(&Frame { above, back }) = (unsafe { self.frame.as_ref() }) else {
                return false;
            };
            if self.is_parent(above) {
                return false;
            }
            if code.contains(&back) {
                self.left -= 1;
                keep(back);
                (self.frame, last) = (above, back);
                continue;
            }
            // The runtime called the last one, perhaps on a new stack.
            // SAFETY: As for `code`.
            // KANI: proof_trap_addresses_of_a_start
            let found = unsafe { find(self.rows, last, true) };
            if found.is_none_or(|found| found.site.reason != NEW_STACK) {
                return false;
            }
            // SAFETY: As in `step`.
            // KANI: proof_trap_addresses_of_a_start
            let Some(waiting) = (unsafe { self.waiting.as_ref() }) else {
                return false;
            };
            (self.frame, self.waiting, last) = (waiting.frame, waiting.earlier, 0);
        }
        true
    }
}

impl<'a> Iterator for Frames<'a> {
    type Item = Found<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(left) = self.left.checked_sub(1) {
            self.left = left;
            let found = self.step()?;
            // Code that nobody wrote has no path.
            if !found.path.is_empty() {
                return Some(found);
            }
        }
        None
    }
}

/// The Finch call that led to the current runtime function.
pub(crate) struct Caller<'a> {
    pub(crate) found: Found<'a>,
    pub(crate) above: Frames<'a>,
}

impl<'a> Caller<'a> {
    pub(crate) fn new(found: Found<'a>, above: Frames<'a>) -> Self {
        Self { found, above }
    }

    /// The first call of generated code on the way up from `frame`. Only frames
    /// of this runtime may be below it.
    ///
    /// # Safety
    /// `frame` is the live record of a function that keeps frame pointers. So do
    /// its callers, up to a null one. The rest is as for [`Frames::new`].
    // KANI: proof_trap_addresses_of_a_start
    #[cfg_attr(any(miri, not(target_arch = "aarch64")), allow(dead_code))]
    pub(crate) unsafe fn above(
        rows: &'a [Row],
        mut frame: *const Frame,
        waiting: *const Waiting,
    ) -> Option<Self> {
        /// As far as the unwinder looks.
        const RUNTIME_DEPTH: usize = 64;
        // SAFETY: The caller supplies the rows.
        // KANI: proof_trap_addresses_of_a_start
        let code = unsafe { code(rows) };
        for _ in 0..RUNTIME_DEPTH {
            // SAFETY: The caller guarantees the chain of records.
            // KANI: proof_trap_addresses_of_a_start
            let &Frame { above, back } = unsafe { frame.as_ref() }?;
            if code.contains(&back) {
                // SAFETY: The caller supplies the rows.
                // KANI: proof_trap_addresses_of_a_start
                if let Some(found) = unsafe { find(rows, back, true) } {
                    // SAFETY: `above` is the record of the function just found.
                    // KANI: proof_trap_addresses_of_a_start
                    let above = unsafe { Frames::new(rows, above, waiting) };
                    return Some(Self { found, above });
                }
            }
            frame = above;
        }
        None
    }

    pub(crate) fn line(&self) -> Line {
        let mut line = Line::new();
        line.place(self.found.site, self.found.path);
        line
    }

    /// Return whether it waits for a key. A second lock is then a closure that
    /// waits for itself.
    pub(crate) fn waits_for_key(&self) -> bool {
        let files = finch_abi::traps::KEY_FILES;
        files.iter().any(|file| self.found.path == file.as_bytes())
    }

    /// Go up to the first caller outside the library, or to the last known one.
    pub(crate) fn outside(mut self) -> Self {
        while self.found.site.reason == LIBRARY_CALL {
            let Some(found) = self.above.next() else {
                break;
            };
            self.found = found;
        }
        self
    }
}

/// The model checkers have no native frames to read.
#[cfg(any(miri, kani))]
pub(crate) fn caller() -> Option<Caller<'static>> {
    None
}
#[cfg(any(miri, kani))]
use caller as near_caller;
#[cfg(any(miri, kani))]
fn rows() -> &'static [Row] {
    &[]
}
#[cfg(not(any(miri, kani)))]
pub(crate) use super::traps::caller;
#[cfg(not(any(miri, kani)))]
use super::traps::{near_caller, rows};

/// The calls that led to some place, from the inside out. It keeps only their
/// return addresses, since a test makes many of these and shows few.
#[derive(Default)]
pub(crate) struct Walked {
    calls: Box<[usize]>,
    /// There are more.
    is_cut: bool,
}

impl Walked {
    /// The calls of the current task, and the address of the innermost frame.
    pub(crate) fn here() -> Option<(Self, usize)> {
        let Caller { found, above } = near_caller()?;
        let frame = above.frame.addr();
        let above = above.below(origins::frame_of_parent());
        let mut calls = vec![found.pc];
        let is_cut = above.addresses(|call| calls.push(call));
        let calls = calls.into_boxed_slice();
        Some((Self { calls, is_cut }, frame))
    }

    fn found(&self) -> impl Iterator<Item = Found<'static>> {
        let rows = rows();
        // SAFETY: These are the rows of the running program.
        // KANI: proof_trap_site_lookup
        let find = move |&call: &usize| unsafe { find(rows, call, true) };
        // A walk ends at a call that has no row.
        self.calls.iter().map_while(find)
    }
}

/// A call on the way of a test.
struct Step<'a> {
    call: Found<'a>,
    /// Zero for the task that failed, one for its parent and so on.
    task: usize,
}

/// How a test got to a check that failed: the calls outside of the library, or
/// all of them in a test of the library itself.
pub(crate) struct Way {
    /// `file:line` of the innermost call.
    pub(crate) place: Option<String>,
    /// One line for each call further out.
    pub(crate) above: String,
}

/// How many calls to show at both ends of a long way.
const FIRST: usize = 12;
const LAST: usize = 4;

impl Way {
    /// `is_check` tells that the innermost call is the check itself.
    pub(crate) fn here(is_check: bool) -> Self {
        let own = Walked::here().map(|(walked, _)| walked);
        let notes = origins::of_current_task();
        let earlier = notes.iter().map(|note| (&note.origin.calls, note.is_start));
        let mut parts = own.iter().map(|own| (own, false)).chain(earlier);
        let (mut steps, mut is_cut, mut task) = (Vec::new(), false, 0);
        while !is_cut && let Some((walked, is_start)) = parts.next() {
            task += usize::from(is_start);
            let calls = walked.found().map(|call| Step { call, task });
            steps.extend(calls);
            is_cut = walked.is_cut || steps.len() > DEPTH;
        }
        steps.truncate(DEPTH);
        Self::along(steps, is_check && own.is_some(), is_cut)
    }

    /// `is_cut` tells that there are calls beyond the last one.
    fn along<'a>(steps: impl IntoIterator<Item = Step<'a>>, is_check: bool, is_cut: bool) -> Self {
        let is_shown = |step: &Step<'_>| {
            let path = step.call.path;
            !path.is_empty() && !path.starts_with(b"stdlib/testing/")
        };
        let steps = steps.into_iter().skip(usize::from(is_check));
        let mut steps: Vec<_> = steps.filter(is_shown).collect();
        if steps.iter().any(|step| step.call.site.reason == CALL) {
            steps.retain(|step| step.call.site.reason == CALL);
        }
        let mut steps = steps.into_iter();
        let place = if is_check { None } else { steps.next() };
        let mut task = place.as_ref().map_or(0, |step| step.task);
        let place = place.map(|step| file_line(&step.call));
        // Whether a task started there, and the place.
        let mut lines: Vec<(bool, String)> = Vec::new();
        // The code that checks the stack of a function has no name.
        for step in steps.filter(|step| !step.call.name.is_empty()) {
            let is_start = step.task > task;
            task = step.task;
            let name = String::from_utf8_lossy(step.call.name);
            let line = format!("at {} in {name}", file_line(&step.call));
            // A recursive function, a closure on the line of its call, or the
            // block around a task that starts on the line of the block.
            let is_known = |last: &(bool, String)| last.1 == line && last.0 >= is_start;
            if !lines.last().is_some_and(is_known) {
                lines.push((is_start, line));
            }
        }
        let lines = lines.into_iter().map(|(is_start, line)| {
            let word = if is_start { "started" } else { "called" };
            format!("{word} {line}")
        });
        let mut lines: Vec<_> = lines.collect();
        let hidden = lines.len().saturating_sub(FIRST + LAST);
        if hidden > 1 {
            let more = format!("and {hidden} more calls");
            lines.splice(FIRST..FIRST + hidden, [more]);
        }
        if is_cut {
            lines.push("and more calls".to_owned());
        }
        let above = lines.iter().map(|line| format!("\n  {line}")).collect();
        Self { place, above }
    }
}

fn file_line(call: &Found<'_>) -> String {
    let path = String::from_utf8_lossy(call.path);
    format!("{path}:{}", call.site.line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_abi::traps::Site;

    fn call(line: u32, reason: u32, path: &'static str, name: &'static str) -> Found<'static> {
        let site = Site {
            offset: 0,
            line,
            column: 1,
            reason,
        };
        Found {
            site,
            path: path.as_bytes(),
            name: name.as_bytes(),
            pc: 0,
        }
    }

    /// The calls of one task.
    fn own(calls: impl IntoIterator<Item = Found<'static>>) -> impl Iterator<Item = Step<'static>> {
        calls.into_iter().map(|call| Step { call, task: 0 })
    }

    #[test]
    fn a_way_leaves_out_the_library_unless_all_of_it_is_there() {
        let library = [
            call(1, LIBRARY_CALL, "stdlib/testing/testing.finch", "fail"),
            call(20, LIBRARY_CALL, "stdlib/http/a_tests.finch", "ask"),
            call(9, LIBRARY_CALL, "stdlib/http/a_tests.finch", ""),
            call(30, LIBRARY_CALL, "stdlib/http/a_tests.finch", "answers"),
        ];
        let way = Way::along(own(library), false, false);
        assert_eq!(way.place.as_deref(), Some("stdlib/http/a_tests.finch:20"));
        assert_eq!(
            way.above,
            "\n  called at stdlib/http/a_tests.finch:30 in answers"
        );
        let program = [
            call(5, CALL, "a.finch", "one"),
            call(6, CALL, "a.finch", "two"),
        ];
        let way = Way::along(own(library.into_iter().chain(program)), false, false);
        assert_eq!(way.place.as_deref(), Some("a.finch:5"));
        assert_eq!(way.above, "\n  called at a.finch:6 in two");
        let way = Way::along(own(library.into_iter().chain(program)), true, false);
        assert_eq!(way.place, None);
        assert!(way.above.starts_with("\n  called at a.finch:5 in one\n"));
    }

    #[test]
    fn a_long_way_keeps_both_ends() {
        let calls = |count| (0..=count).map(|line| call(line, CALL, "a.finch", "down"));
        let lines = |count, is_cut| {
            let above = Way::along(own(calls(count)), true, is_cut).above;
            let lines = above.lines().skip(1).map(str::to_owned);
            lines.collect::<Vec<_>>()
        };
        assert_eq!(lines(17, false).len(), 17);
        let long = lines(1000, true);
        assert_eq!(long.len(), FIRST + 1 + LAST + 1);
        assert_eq!(long[FIRST], "  and 984 more calls");
        assert_eq!(long[FIRST + LAST], "  called at a.finch:1000 in down");
        assert_eq!(long[FIRST + LAST + 1], "  and more calls");
        let same = (0..9).map(|_| call(7, CALL, "a.finch", "down"));
        assert_eq!(Way::along(own(same), true, false).above.lines().count(), 2);
    }
    #[test]
    fn a_way_goes_on_where_each_task_started() {
        let library = |line| call(line, LIBRARY_CALL, "stdlib/tasks/tasks.finch", "withScope");
        let steps = [
            (0, call(1, CALL, "a.finch", "check")),
            (0, call(5, CALL, "a.finch", "test")),
            // One line has the task, its start and the block around it.
            (1, call(5, CALL, "a.finch", "test")),
            (1, library(3)),
            (1, call(5, CALL, "a.finch", "test")),
            (1, call(6, CALL, "a.finch", "outer")),
            // A task that only the library knows, and one that repeats itself.
            (2, library(9)),
            (3, call(7, CALL, "a.finch", "outer")),
            (4, call(7, CALL, "a.finch", "outer")),
        ];
        let steps = || steps.into_iter().map(|(task, call)| Step { call, task });
        let shown = "
  started at a.finch:5 in test
  called at a.finch:6 in outer
  started at a.finch:7 in outer";
        let way = Way::along(steps(), true, false);
        assert_eq!(way.above, format!("\n  called at a.finch:5 in test{shown}"));
        // The library failed in a task that the program did not see.
        let way = Way::along(steps().skip(2), false, false);
        assert_eq!(way.place.as_deref(), Some("a.finch:5"));
        assert!(way.above.starts_with("\n  called at a.finch:5 in test\n"));
    }
}
