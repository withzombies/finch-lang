//! Intentional Finch language-specified fatal traps.
//!
//! Every panicking trap in `finch-rt` is isolated in this module so that the
//! rest of the runtime stays strictly panic-free (`clippy::panic = "deny"`,
//! `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"`).

/// Print why the program stops, tell the runner of a test, and stop.
#[cold]
#[inline(never)]
pub(crate) fn stop(message: &str) -> ! {
    use std::io::Write;
    // Most proofs that release an object can reach this. Kani would follow the
    // whole way to the output, and what it proves ends here.
    if !cfg!(kani) {
        let _ = writeln!(std::io::stderr(), "{message}");
    }
    recorded(message)
}

/// Stop after the message is printed.
fn recorded(message: &str) -> ! {
    if !cfg!(kani) {
        crate::test_log::record(finch_abi::test_case::RecordKind::Stopped, message);
    }
    std::process::abort();
}

/// No allocation or unwinding may follow an impossible checked field size.
#[cold]
#[inline(never)]
pub(crate) fn format_size() -> ! {
    eprintln!("finch precondition failed: f-string field size is out of range");
    std::process::abort();
}

/// Name the line that called the runtime. If a library file of
/// [`finch_abi::traps::NAMES_PROGRAM`] did, name the program's line instead.
#[cold]
#[inline(never)]
pub(crate) fn at_caller(message: std::fmt::Arguments<'_>) -> ! {
    in_program(message, crate::sched::callers::caller())
}

/// Add the line to a message that is printed already, and stop.
fn finish(
    mut error: std::io::StderrLock<'_>,
    message: std::fmt::Arguments<'_>,
    line: Option<crate::sched::traps::Line>,
) -> ! {
    use std::io::Write;
    let line = line.as_ref().map_or(&b""[..], |line| line.text());
    let _ = error.write_all(line);
    let _ = error.write_all(b"\n");
    drop(error);
    let line = String::from_utf8_lossy(line);
    recorded(&format!("finch runtime trap: {message}{line}"))
}

/// A UTF-8 view uses the same bounds contract as an array.
#[cold]
#[inline(never)]
pub(crate) fn string_index(index: i64, len: usize) -> ! {
    at_caller(format_args!(
        "UTF-8 index {index} out of bounds for length {len}"
    ))
}

/// Stop one runaway task before it takes the machine's memory.
#[cold]
#[inline(never)]
pub(crate) fn stack_overflow() -> ! {
    at_caller(format_args!(
        "stack overflow, probably endless recursion, in the function"
    ))
}

/// The compiler passed an object of another kind to a runtime call.
#[cold]
#[inline(never)]
pub(crate) fn wrong_handle(expected: &str) -> ! {
    at_caller(format_args!(
        "expected a {expected} but received another kind of object. This is a fault in the compiler"
    ))
}

/// Both mistakes come from a semaphore as a signal between tasks.
pub(crate) enum SemaphoreMistake {
    NoPermits,
    NotHeld,
}

#[cold]
#[inline(never)]
pub(crate) fn semaphore(mistake: SemaphoreMistake) -> ! {
    at_caller(format_args!(
        "{}",
        match mistake {
            SemaphoreMistake::NoPermits =>
                "Semaphore needs at least one permit. To signal another task, cancel a tasks.Cancellation",
            SemaphoreMistake::NotHeld =>
                "Semaphore.release without a permit. Each acquire gives one permit to release",
        }
    ))
}

/// Both mistakes would leave the task waiting for itself.
#[cold]
#[inline(never)]
pub(crate) fn mutex(error: &crate::sync::MutexError) -> ! {
    use crate::sync::MutexError;
    if matches!(error, MutexError::RecursiveAcquisition { .. })
        && let Some(caller) = crate::sched::callers::caller()
        && caller.waits_for_key()
    {
        in_program(
            "this closure needs the key that it is working on",
            Some(caller),
        )
    }
    at_caller(match error {
        MutexError::RecursiveAcquisition { .. } => {
            format_args!("this task already holds the mutex it is locking")
        }
        MutexError::DuplicateMutex { .. } => {
            format_args!("sync.withLocks received the same mutex twice")
        }
        MutexError::InvalidLockCount { .. } | MutexError::Interrupted(_) => {
            format_args!("invalid mutex request")
        }
    })
}

/// The mistake shows inside the library, so name the line of the program.
/// Print the mistake before going up the stack. If that fails, the message is
/// still complete.
fn in_program(
    message: impl std::fmt::Display,
    caller: Option<crate::sched::callers::Caller<'static>>,
) -> ! {
    use std::io::Write;
    let mut error = std::io::stderr().lock();
    let _ = write!(error, "finch runtime trap: {message}");
    let line = caller.map(|caller| caller.outside().line());
    finish(error, format_args!("{message}"), line)
}

/// The call would wait for a lock that its own update holds, or work until
/// two tasks do the same in opposite order.
#[cold]
#[inline(never)]
pub(crate) fn nested_update() -> ! {
    in_program(
        "a tasks.Combinable was used inside its own update. Use the value that the update receives",
        crate::sched::callers::caller(),
    )
}

/// A negative number of units, or a negative factor.
#[cold]
#[inline(never)]
pub(crate) fn below_zero(number: i64) -> ! {
    in_program(
        format_args!(
            "a time.Duration cannot be negative, but received {number}. For at least zero write n.max(0), or a.subtractingClamped(b) for a - b"
        ),
        crate::sched::callers::caller(),
    )
}

/// Code that cannot stop halfway holds cancellation back and has no way to
/// report one. No program should get here.
#[cold]
#[inline(never)]
pub(crate) fn held_cancel() -> ! {
    in_program(
        if crate::test_case::is_ending() {
            "a test cannot end inside code that has to finish, such as the == or hash of a key"
        } else {
            "a cancellation reached code that has to finish, such as the == or hash of a key"
        },
        crate::sched::callers::caller(),
    )
}

/// Generated code has no unwind tables, so its overflow ends the process.
#[cold]
#[inline(never)]
pub(crate) fn atomic_overflow(op: &str, current: i64, delta: i64) -> ! {
    at_caller(format_args!(
        "Atomic<Int>.{op} overflow: {current} + {delta}"
    ))
}

/// For Rust callers. Traps on checked `Atomic<Int>` signed 64-bit integer overflow without
/// storing a wrapped value.
// INTENTIONAL FINCH TRAP: checked Atomic<Int> signed 64-bit arithmetic overflow
// traps without storing a wrapped value (guide/src/enums-and-matching.md, guide/src/stdlib/sync.md#atomicint).
#[cold]
#[inline(never)]
#[allow(clippy::panic)]
pub(crate) fn trap_atomic_overflow(op: &str, current: i64, delta: i64) -> ! {
    panic!("finch Atomic<Int>.{op} overflow: {current} + {delta}")
}

/// A mismatched actor entry/exit would expose isolated state. Never continue
/// or unwind across the generated C ABI after detecting a broken pairing.
#[cold]
#[inline(never)]
pub(crate) fn actor_invariant(reason: &str) -> ! {
    stop(&format!(
        "finch runtime trap: actor turn invariant violated: {reason}"
    ))
}

/// The search for unreachable actors declared an object dead that a task still
/// uses. Its memory is about to be freed.
#[cold]
#[inline(never)]
pub(crate) fn retained_dead_object() -> ! {
    stop(
        "finch runtime trap: this is a fault of Finch and not of your program. \
         The search for unreachable actors was about to free an object that a task still uses. \
         Please report it with the steps that lead here.",
    )
}

/// Tasks that wait for each other, where nothing can cancel any of them. The
/// runtime never takes a turn or a mutex away and never unwinds across a C ABI.
#[cold]
#[inline(never)]
pub(crate) fn deadlock(edges: &[String]) -> ! {
    let mut message = String::from("finch runtime trap: deadlock (confirmed wait cycle)");
    for edge in edges {
        message.push_str("\n  ");
        message.push_str(edge);
    }
    stop(&message)
}

/// The same report for a cycle that a cancellation could still end. A closed
/// stderr is no reason to stop the program.
#[cold]
#[inline(never)]
pub(crate) fn warn_wait_cycle(edges: &[String], last: bool) {
    use std::io::Write as _;
    const EDGES: usize = 32;
    let mut text = String::from(
        "finch runtime warning: these tasks wait for each other. \
         They continue only if one of them is cancelled.\n",
    );
    for edge in edges.iter().take(EDGES) {
        text.push_str(&format!("  {edge}\n"));
    }
    if edges.len() > EDGES {
        text.push_str(&format!("  and {} more waits\n", edges.len() - EDGES));
    }
    if last {
        text.push_str("  Further warnings of this kind are not printed.\n");
    }
    let _ = std::io::stderr().lock().write_all(text.as_bytes());
}
