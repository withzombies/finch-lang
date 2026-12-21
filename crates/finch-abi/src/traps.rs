//! The table that explains a trap instruction after it stops a program.
//!
//! Generated code checks arithmetic with a single illegal instruction. The
//! compiler records what each one means in an object-file section, and the
//! runtime reads that section only while the process is already dying.
//!
//! Each function with traps adds one [`Row`]. It points at `u32` words in
//! native byte order: the number of sites, the path length in bytes, four
//! words for each [`Site`], then the UTF-8 path of the Finch source file.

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

/// One trap instruction. Line zero means that the source is unknown.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Site {
    /// Distance from the start of the function.
    pub offset: u32,
    pub line: u32,
    pub column: u32,
    pub reason: u32,
}

pub const HEADER_WORDS: usize = 2;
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
        _ => "illegal instruction",
    }
}
