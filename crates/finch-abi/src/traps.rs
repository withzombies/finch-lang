//! The table that finds the source line after a trap stops a program.
//!
//! Generated code checks arithmetic with a single illegal instruction. The
//! compiler records what each one means in an object-file section, and the
//! runtime reads that section only while the process is already dying.
//!
//! A function that uses one of [`CALLS`] also lists its return addresses. Those
//! runtime functions detect a mistake themselves, such as an array index out
//! of bounds, and look up their caller to name its line. A function that calls
//! one of [`NAMES_PROGRAM`] lists them too, because a closure that waits for
//! itself should name the line of the program and not one in the library. In a
//! test program every function lists its calls, so that a failure can tell how
//! the test got there.
//!
//! Each function with traps adds one [`Row`]. The rows stand in the order of
//! their functions, so a search can halve them. A row points at `u32` words in
//! native byte order: the number of sites, the lengths of the path and of the
//! name in bytes, four words for each [`Site`], then the UTF-8 path of the Finch
//! source file and the name of the function. Only a test program has names, and
//! only for the body of a function, not for the code that checks its stack.

/// Section name in the `__DATA` segment on macOS.
pub const MACHO_SECTION: &str = "__finch_traps";
/// Section name on Linux. The linker defines `__start_` and `__stop_` symbols
/// for a section whose name is a C identifier.
pub const ELF_SECTION: &str = "finch_traps";

/// One function whose machine code can trap.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Row {
    pub function: *const u8,
    pub sites: *const u32,
}

/// One trap instruction, or one call with reason [`CALL`]. Line zero means
/// that the source is unknown.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    /// Distance from the start of the function to the instruction, or to the
    /// return address of a call.
    pub offset: u32,
    pub line: u32,
    pub column: u32,
    pub reason: u32,
}

pub const HEADER_WORDS: usize = 3;
pub const SITE_WORDS: usize = 4;

pub const OVERFLOW: u32 = 1;
pub const DIVISION_BY_ZERO: u32 = 2;
pub const CONVERSION: u32 = 3;
pub const INDEX: u32 = 4;
pub const NIL: u32 = 5;
pub const CONSUMED: u32 = 6;
pub const ASSERTION: u32 = 7;
pub const PRECONDITION: u32 = 8;
pub const UNREACHABLE: u32 = 9;
pub const CALL_STATUS: u32 = 10;
/// A return address. It explains no signal by itself.
pub const CALL: u32 = 11;
/// A return address inside the standard library.
pub const LIBRARY_CALL: u32 = 12;
/// A call was cancelled while its field had no value. The compiler rules this
/// out, and going on would be worse than stopping.
pub const EMPTY_FIELD: u32 = 14;
/// The return address in the code that starts a function on a new stack. Its
/// own caller is the runtime, which knows where the function was called.
pub const NEW_STACK: u32 = 13;

/// Whether a site is a return address.
#[must_use]
pub const fn is_call(reason: u32) -> bool {
    matches!(reason, CALL | LIBRARY_CALL | NEW_STACK)
}

/// Where the standard library lives in the names of its source files.
pub const LIBRARY_DIR: &str = "stdlib/";
/// Library files whose callers list their return addresses: the turns of a
/// key, `Combinable`, the factories of `Duration`, the module `testing` and an
/// index of a collection written in Finch.
pub const NAMES_PROGRAM: [&str; 5] = [
    "stdlib/core/deque.finch",
    "stdlib/sync/",
    "stdlib/tasks/tasks.finch",
    "stdlib/time/duration.finch",
    "stdlib/testing/",
];
/// Tasks wait here for a key, of a `Cache` and of a `ConcurrentMap`. A mutex in
/// these files is locked twice only by a closure that needs the key it is
/// working on.
pub const KEY_FILES: [&str; 2] = ["stdlib/sync/cache.finch", "stdlib/sync/concurrent.finch"];

/// Runtime functions that name their caller's line in a message. The last
/// three can warn about endlessly nested tasks. The others stop the program or
/// the test.
pub const CALLS: [&str; 18] = [
    crate::symbols::RT_ARRAY_GET,
    crate::symbols::RT_ARRAY_SET,
    crate::symbols::RT_SEMAPHORE_NEW,
    crate::symbols::RT_MUTEX_LOCK,
    crate::symbols::RT_MUTEX_LOCK_MULTI,
    crate::symbols::RT_ATOMIC_ADD,
    crate::symbols::RT_ATOMIC_FETCH_ADD,
    crate::symbols::RT_HELD_CANCEL,
    "rt_string_byte_at",
    "rt_task_nested_update",
    "rt_time_below_zero",
    "rt_test_fail",
    "rt_test_skip",
    "rt_draw_show",
    "rt_test_afterwards_closure",
    "rt_scope_spawn_closure_void",
    "rt_scope_claim_next",
    "rt_par_spawn_owned",
];

/// The text after `finch runtime trap: `.
#[must_use]
pub const fn message(reason: u32) -> &'static str {
    match reason {
        OVERFLOW => "integer overflow",
        DIVISION_BY_ZERO => "division by zero",
        CONVERSION => "number does not fit the integer type",
        INDEX => "index out of bounds",
        NIL => "force unwrap of nil",
        CONSUMED => "consuming closure already invoked",
        ASSERTION => "assertion failed",
        PRECONDITION => "precondition failed",
        UNREACHABLE => "unreachable code",
        CALL_STATUS => "invalid call status",
        EMPTY_FIELD => "a call was cancelled while its field had no value",
        _ => "illegal instruction",
    }
}
