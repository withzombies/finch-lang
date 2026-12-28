//! Changes of Finch code for `finch mutate`: what else could stand at a place,
//! and a program that holds all of these forms at once.
//!
//! A [`Transform`] looks at a [`Place`] and says other forms. The [catalog](Kind)
//! lists all transforms. [`check_changed`] type checks a package and puts every
//! form beside the code that a person wrote. Each has a number, and a process of
//! the finished program uses one of them at most, or none.

mod build;
mod catalog;
mod change;
mod check;
mod convert;
mod interface;
mod neighbors;
mod places;
mod rewriter;
mod transforms;
mod unchanged;
mod written;

pub use catalog::Kind;
pub use change::{Change, ChangePlace, Dropped, Scope, Selection};
pub use check::{Changed, check_changed};
pub use interface::{Make, Neighbor, Number, Operand, Operator, Place, Sign, Statement, Transform};
pub use neighbors::NEIGHBORS;
pub use unchanged::{Arguments, KEPT_CALLS, UNCHANGED_CALLS, UNCHANGED_TRAITS, UnchangedCall};
