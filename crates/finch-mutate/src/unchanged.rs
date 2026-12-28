//! Where nothing is changed, because no test should ask for it: messages for
//! people and sizes that only save work. This is a list of declarations. Nothing
//! is guessed from a name or a text.

use finch_sema::rewrite::Tools;
use finch_sema::{CallTarget, WellKnown};

/// A function of the library, and the arguments of its calls that stay.
pub struct UnchangedCall {
    /// As an import names it. Empty for the prelude and the built-in types.
    pub module: &'static str,
    pub function: &'static str,
    pub arguments: Arguments,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arguments {
    All,
    /// The one at this position.
    At(usize),
}

impl Arguments {
    pub(crate) fn has(self, position: usize) -> bool {
        match self {
            Self::All => true,
            Self::At(only) => only == position,
        }
    }
}

const fn all(module: &'static str, function: &'static str) -> UnchangedCall {
    UnchangedCall {
        module,
        function,
        arguments: Arguments::All,
    }
}

const fn at(module: &'static str, function: &'static str, position: usize) -> UnchangedCall {
    UnchangedCall {
        module,
        function,
        arguments: Arguments::At(position),
    }
}

/// The guide shows this list, and a test compares the two.
pub const UNCHANGED_CALLS: [UnchangedCall; 12] = [
    all("", "print"),
    all("log", "log"),
    all("log", "trace"),
    all("log", "debug"),
    all("log", "info"),
    all("log", "warn"),
    all("log", "error"),
    // The text. The condition is a condition like any other.
    at("", "assert", 1),
    at("", "precondition", 1),
    // Capacities.
    at("", "buffer", 0),
    at("mem", "withBuffer", 0),
    at("mem", "checkout", 0),
];

/// The traits whose methods only make text for people.
pub const UNCHANGED_TRAITS: [WellKnown; 2] = [WellKnown::Display, WellKnown::Debug];

/// The arguments of this call that stay as they are. `module` is the one with
/// the call: a library still tests what it does itself.
pub(crate) fn unchanged_arguments(
    target: &CallTarget,
    module: &str,
    tools: &dyn Tools,
) -> Option<Arguments> {
    let def = match target {
        CallTarget::Direct { def_id, .. } => *def_id,
        CallTarget::TraitConformance { method_def, .. }
        | CallTarget::GenericTrait { method_def, .. }
        | CallTarget::ExistentialWitness { method_def, .. } => *method_def,
        _ => return None,
    };
    let (owner, name) = tools.declared_name(def)?;
    if owner == module {
        return None;
    }
    let mut calls = UNCHANGED_CALLS.iter();
    let call = calls.find(|call| call.module == owner && call.function == name)?;
    Some(call.arguments)
}
