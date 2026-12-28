//! A checked execution engine for Finch's monomorphized, ARC-elaborated MIR.
//!
//! The interpreter and native backend consume the same IR. This crate does
//! not link the Finch runtime or call native functions. In particular, a
//! Finch reference is an allocation number, never a host address. An operation
//! outside the supported single-task subset stops execution at that instruction.

#![forbid(unsafe_code)]

mod eval;
mod frame;
mod heap;
mod machine;
mod number;
mod runtime;
mod value;

use std::collections::BTreeSet;

use finch_mir::{BlockId, MirModule, Span};

/// Execution limits apply independently to each run. `argv` includes the
/// program name at position zero, just as it does in a native process.
#[derive(Clone, Debug)]
pub struct Options {
    pub max_steps: u64,
    pub max_frames: usize,
    pub argv: Vec<String>,
    /// How many recently executed instructions to retain for debugging.
    pub trace_depth: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_steps: 50_000_000,
            max_frames: 1024,
            argv: vec!["finch".into()],
            trace_depth: 0,
        }
    }
}

/// Counts describe one execution. Optimizations can change all of these.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub steps: u64,
    pub calls: u64,
    pub max_depth: usize,
    pub allocations: u64,
    pub peak_live: usize,
    pub cursor_allocations: u64,
    pub drops: u64,
    /// References added to an object that already had one.
    pub retains: u64,
}

/// Preserve the program's output even if a later instruction fails.
#[derive(Debug)]
pub struct Execution {
    pub stdout: String,
    pub stderr: String,
    pub status: Result<i32, Failure>,
    pub stats: Stats,
    /// The places that the program came to, if it has marks.
    pub marks: BTreeSet<u32>,
    pub trace: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureKind {
    /// A defined Finch trap (for example a checked addition overflow).
    Trap,
    /// A broken MIR invariant or ownership error.
    InvalidMir,
    /// The program reached an operation the interpreter does not model.
    Unsupported,
    /// Work, storage, output or call-depth budget exhausted.
    Limit,
    /// A cancellation or error reached the entry point.
    Unhandled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Site {
    pub function: String,
    pub block: BlockId,
    pub instruction: String,
    pub span: Span,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
    /// Innermost instruction first, then the suspended call sites.
    pub stack: Vec<Site>,
}

/// Run the entry point of a module after the normal MIR pipeline. The CLI
/// passes a verified module. Accepting a `MirModule` also lets compiler tests
/// inject a bad instruction and exercise the dynamic checks independently.
pub fn run(module: &MirModule, options: &Options) -> Execution {
    machine::Machine::new(module, options).execute()
}

#[derive(Debug)]
struct Fault(FailureKind, String);

type Eval<T> = Result<T, Fault>;

fn invalid(message: impl Into<String>) -> Fault {
    Fault(FailureKind::InvalidMir, message.into())
}

fn unsupported(message: impl Into<String>) -> Fault {
    Fault(FailureKind::Unsupported, message.into())
}

fn trap(message: impl Into<String>) -> Fault {
    Fault(FailureKind::Trap, message.into())
}

fn limit(message: impl Into<String>) -> Fault {
    Fault(FailureKind::Limit, message.into())
}
