//! Name the Finch calls that led to a runtime function.
//!
//! Generated code keeps frame pointers. Each function that this walk passes
//! has a row in the table of [`finch_abi::traps`], so the walk reads only frames
//! of generated code and ends at the first other one, such as the start of a
//! task. A body on a segment of its own ends there too, and the runtime knows
//! which function waits for it.

use finch_abi::traps::{CALL, LIBRARY_CALL, NEW_STACK, Row};

use super::segments::Waiting;
use super::traps::{Found, Line, find};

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
            left: DEPTH,
        }
    }

    /// One frame up, across at most one change of the stack.
    fn step(&mut self) -> Option<Found<'a>> {
        // SAFETY: `new` got a live record of generated code or null. Each later
        // one belongs to a function that a row named, so it is generated code
        // too. Its caller waits for it and keeps its own record.
        // KANI: proof_trap_caller_outside_the_library
        let &Frame { above, back } = unsafe { self.frame.as_ref() }?;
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
    above: Frames<'a>,
}

impl<'a> Caller<'a> {
    pub(crate) fn new(found: Found<'a>, above: Frames<'a>) -> Self {
        Self { found, above }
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
#[cfg(not(any(miri, kani)))]
pub(crate) use super::traps::caller;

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
        let Some(Caller { found, mut above }) = caller() else {
            return Self::along([], is_check, false);
        };
        let calls: Vec<_> = std::iter::once(found).chain(above.by_ref()).collect();
        Self::along(calls, is_check, above.left == 0)
    }

    /// `is_cut` tells that there are calls beyond the last one.
    fn along<'a>(calls: impl IntoIterator<Item = Found<'a>>, is_check: bool, is_cut: bool) -> Self {
        let is_helper = |call: &Found<'_>| call.path.starts_with(b"stdlib/testing/");
        let calls = calls.into_iter().skip(usize::from(is_check));
        let mut calls: Vec<_> = calls.filter(|call| !is_helper(call)).collect();
        if calls.iter().any(|call| call.site.reason == CALL) {
            calls.retain(|call| call.site.reason == CALL);
        }
        let mut calls = calls.into_iter();
        let place = if is_check { None } else { calls.next() };
        let place = place.map(|call| file_line(&call));
        // The code that checks the stack of a function has no name.
        let named = calls.filter(|call| !call.name.is_empty());
        let mut lines: Vec<_> = named
            .map(|call| {
                let name = String::from_utf8_lossy(call.name);
                format!("called at {} in {name}", file_line(&call))
            })
            .collect();
        // A recursive function or a closure on the line of its call.
        lines.dedup();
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
        }
    }

    #[test]
    fn a_way_leaves_out_the_library_unless_all_of_it_is_there() {
        let library = [
            call(1, LIBRARY_CALL, "stdlib/testing/testing.finch", "fail"),
            call(20, LIBRARY_CALL, "stdlib/http/a_tests.finch", "ask"),
            call(9, LIBRARY_CALL, "stdlib/http/a_tests.finch", ""),
            call(30, LIBRARY_CALL, "stdlib/http/a_tests.finch", "answers"),
        ];
        let way = Way::along(library, false, false);
        assert_eq!(way.place.as_deref(), Some("stdlib/http/a_tests.finch:20"));
        assert_eq!(
            way.above,
            "\n  called at stdlib/http/a_tests.finch:30 in answers"
        );
        let program = [
            call(5, CALL, "a.finch", "one"),
            call(6, CALL, "a.finch", "two"),
        ];
        let way = Way::along(library.into_iter().chain(program), false, false);
        assert_eq!(way.place.as_deref(), Some("a.finch:5"));
        assert_eq!(way.above, "\n  called at a.finch:6 in two");
        let way = Way::along(library.into_iter().chain(program), true, false);
        assert_eq!(way.place, None);
        assert!(way.above.starts_with("\n  called at a.finch:5 in one\n"));
    }

    #[test]
    fn a_long_way_keeps_both_ends() {
        let calls = |count| (0..=count).map(|line| call(line, CALL, "a.finch", "down"));
        let lines = |count, is_cut| {
            let above = Way::along(calls(count), true, is_cut).above;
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
        assert_eq!(Way::along(same, true, false).above.lines().count(), 2);
    }
}
