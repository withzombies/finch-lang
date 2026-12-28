//! Where nothing is changed, because no test should ask for it: messages for
//! people and sizes that only save work. This is a list of declarations. Nothing
//! is guessed from a name or a text.

use finch_sema::rewrite::Tools;
use finch_sema::{CallTarget, DefId, WellKnown};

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
    // Only a program that stops can show another check.
    all("", "precondition"),
    all("", "assert"),
    all("log", "log"),
    all("log", "trace"),
    all("log", "debug"),
    all("log", "info"),
    all("log", "warn"),
    all("log", "error"),
    // Capacities.
    at("", "buffer", 0),
    at("mem", "withBuffer", 0),
    at("mem", "checkout", 0),
];

/// The traits whose methods only make text for people.
pub const UNCHANGED_TRAITS: [WellKnown; 2] = [WellKnown::Display, WellKnown::Debug];

/// Calls that no kind leaves out. A pause shows only in the time that a test takes.
pub const KEPT_CALLS: [(&str, &str); 2] = [("tasks", "sleep"), ("tasks", "yieldNow")];

/// The trait whose method calls itself on each part of a value, and no kind leaves
/// out one of those calls. With a part less, sets and dictionaries are only slower.
/// Such a call anywhere else can make a number that somebody keeps.
pub(crate) const KEPT_IN_ITSELF: WellKnown = WellKnown::Hashable;

/// Whether `target` is the method of [`KEPT_IN_ITSELF`].
pub(crate) fn is_part_of_hash(target: &CallTarget) -> bool {
    match target {
        CallTarget::TraitConformance { trait_def, .. }
        | CallTarget::GenericTrait { trait_def, .. }
        | CallTarget::ExistentialWitness { trait_def, .. } => *trait_def == KEPT_IN_ITSELF.def_id(),
        _ => false,
    }
}

/// Whether a test can be asked to notice that this call is gone.
pub(crate) fn can_leave_out(target: &CallTarget, module: &str, tools: &dyn Tools) -> bool {
    if unchanged_arguments(target, module, tools) == Some(Arguments::All) {
        return false;
    }
    let name = declared(target).and_then(|def| tools.declared_name(def));
    name.is_none_or(|name| !KEPT_CALLS.contains(&name))
}

fn declared(target: &CallTarget) -> Option<DefId> {
    match target {
        CallTarget::Direct { def_id, .. } => Some(*def_id),
        CallTarget::TraitConformance { method_def, .. }
        | CallTarget::GenericTrait { method_def, .. }
        | CallTarget::ExistentialWitness { method_def, .. } => Some(*method_def),
        _ => None,
    }
}

/// The arguments of this call that stay as they are. `module` is the one with
/// the call: a library still tests what it does itself.
pub(crate) fn unchanged_arguments(
    target: &CallTarget,
    module: &str,
    tools: &dyn Tools,
) -> Option<Arguments> {
    let def = declared(target)?;
    let (owner, name) = tools.declared_name(def)?;
    if owner == module {
        return None;
    }
    let mut calls = UNCHANGED_CALLS.iter();
    let call = calls.find(|call| call.module == owner && call.function == name)?;
    Some(call.arguments)
}
