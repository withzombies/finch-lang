//! Decide which calls and variables can read a value without a claim of
//! their own (`docs/rfcs/open/shared-object-calls.md`).
//!
//! A function *keeps* a parameter if the last use of it stores, returns or
//! captures it, gives it to another task or to an operation that can change
//! it in place, or passes it to a parameter that is kept. The caller hands
//! over a kept argument. It lends every other one, and holds it until the
//! call has returned by any of its exits.
//!
//! It also keeps a parameter if a call, an allocation or a loop can follow
//! the place where the function would end it. So a lent value never stays for
//! a wait or for work that has nothing to do with it.
//!
//! Inside a function the same holds for a variable that only reads. It
//! borrows from the local that it was read from, its *holder*, if that local
//! keeps its value for as long as the variable is read. It can also read an
//! element of an array that such a local holds.
//!
//! A wrong decision here only moves a retain to another place.
//! [`crate::verify`] checks the result independently.

mod ends;
mod entries;
mod locals;
mod parameters;

use finch_abi::builtins::Ownership;

use crate::ir::{MirCallee, Place, Projection};

pub(super) use locals::{literals as static_string_locals, locals};
pub(super) use parameters::parameters;

/// What [`parameters`] and [`locals`] decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BorrowStats {
    /// Parameters that the caller lends.
    pub parameters: usize,
    /// Variables and temporary values that read without a claim.
    pub locals: usize,
    /// Second entries for trait tables, which hand arguments over.
    pub entries: usize,
}

/// Does a write to this place change the value inside its local?
pub(crate) fn changes_local(dest: &Place) -> bool {
    !dest
        .projections
        .iter()
        .any(|step| matches!(step, Projection::ClassField(_)))
}

/// A built-in that takes no claim but writes into a buffer with one owner.
pub(crate) fn changes_borrowed(callee: &MirCallee, index: usize) -> bool {
    let MirCallee::Builtin(id) = callee else {
        return false;
    };
    id.declaration()
        .params
        .get(index)
        .is_some_and(|param| param.ty.input_ownership() == Ownership::ExclusiveBorrow)
}
