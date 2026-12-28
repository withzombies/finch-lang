//! The table of runtime calls whose C signature needs more than the MIR
//! arguments. [`plan`] states each of them once: what the runtime receives
//! in the place of each argument and what it reports about the result.
//! Codegen lowers a call from its plan, and the verifier compares the plan
//! and the types of the call with the signature of the function.

use finch_abi::builtins::{Scalar, Type};
use finch_abi::status::Failure;
use finch_abi::symbols::*;

use crate::ir::MirType;

/// A type that a call names through its arguments or its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Of {
    Arg(usize),
    /// What an array, set or stream argument holds.
    Item(usize),
    /// What a callback argument returns.
    Returned(usize),
    Result,
    ResultItem,
}

impl Of {
    pub fn ty<'a>(
        self,
        arg: impl Fn(usize) -> Option<&'a MirType>,
        result: Option<&'a MirType>,
    ) -> Option<&'a MirType> {
        let item = |ty: &'a MirType| match ty {
            MirType::Stream(item) | MirType::Array(item) | MirType::Set(item) => Some(&**item),
            _ => None,
        };
        match self {
            Self::Arg(index) => arg(index),
            Self::Item(index) => arg(index).and_then(item),
            Self::Returned(index) => match arg(index)? {
                MirType::Closure { ret, .. } => Some(ret),
                _ => None,
            },
            Self::Result => result,
            Self::ResultItem => result.and_then(item),
        }
    }
}

/// Is this the MIR type of an argument or result of a builtin? A value with
/// parts is none of these.
pub fn is_leaf(expected: Type, actual: &MirType) -> bool {
    let items = |bits| {
        let item = MirType::Int {
            bits,
            signed: false,
        };
        matches!(actual, MirType::Array(element) if **element == item)
    };
    match expected {
        Type::Int => *actual == MirType::i64(),
        Type::UInt => *actual == MirType::u64(),
        Type::Bool => *actual == MirType::Bool,
        Type::Float64 => *actual == MirType::Float64,
        Type::Text => *actual == MirType::String,
        Type::Bytes | Type::ExclusiveBytes => items(8),
        Type::Utf16Units => items(16),
        Type::Utf32Units | Type::Scalars => items(32),
        Type::Tuple(_) | Type::Optional(_) | Type::Fallible(_) => false,
    }
}

/// What the runtime hands to a callback, or what it takes back from one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Passed {
    /// A value of this type. The runtime sizes its memory from the table of
    /// the type, which the same plan passes.
    Value(Of),
    /// `nil` or a value of this type.
    Optional(Of),
    /// One word that the runtime itself makes or reads.
    Word(Scalar),
    Nothing,
}

/// What the runtime receives in the place of one or two C arguments.
#[derive(Debug, Clone, Copy)]
pub enum Arg {
    /// Every MIR argument, unchanged.
    Words,
    /// One MIR argument, unchanged.
    Word(usize),
    /// One MIR argument, unchanged, that supplies the items: a stream, or an
    /// array if the function takes a buffer. In any other object the runtime
    /// would find no items.
    Source(usize),
    /// The address of a copy of an argument.
    Address(usize),
    /// The elements of an array of handles.
    Data(usize),
    /// The cell of the constant or module value that a literal names.
    Cell(usize),
    /// The tables for an array element, a set and a dictionary.
    Elems(Of),
    Members(Of),
    Entries(Of),
    /// Whether values of this type can be part of a cycle.
    Cyclic(Of),
    /// A function that takes its arguments by address, and its environment.
    /// The closure has these parameters and this result.
    Callback(usize, &'static [Passed], Passed),
    /// The function that calls a closure without parameters, and its context.
    Body(usize),
    /// The function that accepts the next connection of a listener.
    Accept,
    /// The offset of the second item in a pair and of the item in `.some`.
    SecondOffset,
    ItemOffset,
    Null,
    /// The line of the call, as an address and a length, for a report.
    Site,
    /// The file of the call, as an address and a length, and its line.
    FileLine,
    /// Where the runtime writes the result, whether there is one, and the
    /// message of an error.
    Out,
    Found,
    Message,
}

/// What the runtime reports about the result.
#[derive(Debug, Clone, Copy)]
pub enum Reply {
    /// It returns the result.
    Value,
    /// It fills the result slot.
    Filled,
    /// It returns how the call ended, and fills the result slot on success.
    Status,
    /// It returns whether it filled the slot of an optional.
    Optional,
    /// It returns how the call ended and writes whether there is an item.
    Next,
    /// It returns -1 for `.ok` or the case of an error.
    Checked(Failure, Width),
    /// It returns which side ended the call. The outcome of the body is in
    /// memory that the callback knows.
    Boundary,
}

/// How much the runtime writes for `.ok` of a checked call.
#[derive(Debug, Clone, Copy)]
pub enum Width {
    /// One word at most.
    One,
    /// Two words. Only datagrams have them, for their bytes and their senders.
    Two,
}

/// How to make a call with this many MIR arguments, for one that needs it.
/// Without a plan, the runtime receives [`Arg::Words`] and [`Reply::Value`]
/// says what it returns.
pub fn plan(name: &str, args: usize) -> Option<(&'static [Arg], Reply)> {
    use Arg::*;
    use Of::{Item, ResultItem, Returned};
    use Passed::{Nothing, Optional as Maybe, Value as The, Word as Made};
    use Reply::*;
    /// A worker gets an item and the feeder for more of them.
    const WORK: &[Passed] = &[The(Item(0)), Made(Scalar::Object)];
    let spelled: (&'static [Arg], Reply) = match name {
        // A failed check: its text, then where the check is.
        RT_ASSERT_FAIL | RT_PRECONDITION_FAIL => (&[Words, FileLine], Value),
        RT_TEST_NOTE => (&[Word(0), FileLine], Value),
        // Always answers that the task is cancelled, so the call leaves
        // by its cancellation edge.
        RT_TEST_REQUIRE => (&[Word(0), FileLine], Status),
        // Codegen makes these calls by hand, around a check of its own.
        RT_ACTOR_ENTER => (&[Word(0), Site], Status),
        RT_SCOPE_DRAIN => (&[Word(0), Out], Status),
        RT_TASKS_WITH_CANCELLATION_RUN => (&[Word(0), Body(1)], Boundary),
        RT_MODULE_ATOMIC | RT_MODULE_SERVICE | RT_CONSTANT_KEEP => (&[Cell(0), Word(1)], Value),
        RT_ARRAY_NEW => (&[Word(0), Elems(ResultItem)], Value),
        RT_SET_NEW => (&[Word(0), Members(ResultItem)], Value),
        RT_DICT_NEW => (&[Word(0), Entries(Of::Result)], Value),
        RT_ARRAY_PUSH => (&[Word(0), Address(1), Elems(ResultItem)], Value),
        RT_ARRAY_INSERT => (&[Word(0), Address(1), Elems(ResultItem), Word(2)], Value),
        RT_SET_INSERT => (&[Word(0), Address(1), Members(ResultItem)], Value),
        RT_DICT_INSERT => (
            &[Word(0), Address(1), Address(2), Entries(Of::Result)],
            Value,
        ),
        RT_DICT_GET => (&[Word(0), Address(1), Out], Optional),
        RT_DICT_REMOVE | RT_DICT_CONTAINS_KEY | RT_SET_CONTAINS | RT_SET_REMOVE
        | RT_FEEDER_PUSH => (&[Word(0), Address(1)], Value),
        RT_STRING_SLICE_UTF8 | RT_STRING_BYTE_OFFSET_OF | RT_STRING_FROM_UTF8_ARRAY => {
            (&[Words, Out], Optional)
        }
        RT_SEMAPHORE_ACQUIRE_WITHIN => (&[Word(0), Word(1)], Value),
        RT_MUTEX_LOCK => (&[Word(0), Site], Status),
        RT_MUTEX_LOCK_MULTI => (&[Data(0), Word(1), Site], Status),
        RT_MUTEX_UNLOCK_MULTI => (&[Data(0), Word(1)], Status),

        RT_TASK_BIND => (&[Word(0), Address(1), Elems(Of::Arg(1))], Value),
        RT_TASK_READ => (&[Word(0), Address(1), Elems(Of::Arg(1)), Out], Filled),
        RT_TASKS_PAR_RACE => (
            &[
                Callback(0, &[], The(Of::Result)),
                Callback(1, &[], The(Of::Result)),
                Elems(Of::Result),
                Out,
            ],
            Status,
        ),

        RT_STREAM_CURSOR_NEXT => (&[Word(0), Found, Out], Next),
        RT_STREAM_FROM_ARRAY | RT_STREAM_LATEST => (&[Source(0), Elems(Item(0))], Value),
        RT_STREAM_FROM_SET => (&[Word(0), Members(Item(0)), Elems(Item(0))], Value),
        RT_STREAM_FROM_PULL => (
            &[
                Callback(0, &[Made(Scalar::Pointer)], The(Returned(0))),
                Callback(1, &[The(Returned(0))], Maybe(ResultItem)),
                Elems(Returned(0)),
                Elems(Returned(1)),
                Elems(ResultItem),
                ItemOffset,
            ],
            Value,
        ),
        RT_STREAM_MAP => (
            &[
                Source(0),
                Callback(1, &[The(Item(0))], The(ResultItem)),
                Elems(Item(0)),
                Elems(ResultItem),
            ],
            Value,
        ),
        RT_STREAM_FILTER => (
            &[
                Source(0),
                Callback(1, &[The(Item(0))], Made(Scalar::Bool)),
                Elems(Item(0)),
            ],
            Value,
        ),
        RT_STREAM_CHAIN | RT_STREAM_MERGE_TWO => {
            (&[Source(0), Source(1), Elems(ResultItem)], Value)
        }
        RT_STREAM_MERGE_ARRAY => (&[Source(0), Elems(ResultItem)], Value),
        RT_STREAM_ZIP => (
            &[
                Source(0),
                Source(1),
                Elems(Item(0)),
                Elems(Item(1)),
                Elems(ResultItem),
                SecondOffset,
            ],
            Value,
        ),
        RT_STREAM_BATCHED => (
            &[Source(0), Word(1), Word(2), Elems(Item(0)), Cyclic(Item(0))],
            Value,
        ),
        RT_STREAM_BUFFER => (&[Source(0), Word(1), Elems(Item(0))], Value),
        RT_STREAM_PAR_MAP => (
            &[
                Source(0),
                Word(1),
                Word(2),
                Word(3),
                Callback(4, &[The(Item(0))], The(ResultItem)),
                Elems(Item(0)),
                Elems(ResultItem),
            ],
            Value,
        ),
        RT_STREAM_TO_ARRAY => (&[Source(0), Elems(Item(0)), Cyclic(Item(0)), Out], Status),
        RT_STREAM_PAR_EACH | RT_ARRAY_PAR_EACH => (
            &[
                Source(0),
                Word(1),
                Callback(2, &[The(Item(0))], Nothing),
                Elems(Item(0)),
            ],
            Status,
        ),
        RT_STREAM_PAR_REDUCE | RT_ARRAY_PAR_REDUCE => (
            &[
                Source(0),
                Word(1),
                Callback(2, &[], The(Of::Result)),
                Callback(3, &[The(Of::Result), The(Item(0))], The(Of::Result)),
                Callback(4, &[The(Of::Result), The(Of::Result)], The(Of::Result)),
                Elems(Item(0)),
                Elems(Of::Result),
                Out,
            ],
            Status,
        ),
        RT_ARRAY_PAR_MAP => (
            &[
                Source(0),
                Word(1),
                Word(2),
                Callback(3, &[The(Item(0))], The(ResultItem)),
                Elems(Item(0)),
                Elems(ResultItem),
                Cyclic(ResultItem),
                Out,
            ],
            Status,
        ),
        // With a key for each item, the worklist drops duplicates.
        RT_STREAM_WORKLIST if args == 5 => (
            &[
                Source(0),
                Word(1),
                Word(2),
                Callback(3, &[The(Item(0))], The(Returned(3))),
                Members(Returned(3)),
                Callback(4, WORK, The(ResultItem)),
                Elems(Item(0)),
                Elems(ResultItem),
            ],
            Value,
        ),
        RT_STREAM_WORKLIST => (
            &[
                Source(0),
                Word(1),
                Word(2),
                Null,
                Null,
                Null,
                Callback(3, WORK, The(ResultItem)),
                Elems(Item(0)),
                Elems(ResultItem),
            ],
            Value,
        ),
        RT_LISTENER_CONNECTIONS_STREAM => (&[Word(0), Accept, Elems(ResultItem)], Value),

        _ => return checked(name, args),
    };
    Some(spelled)
}

/// The plan of a checked call, from the row of the function: its words, where
/// the value of `.ok` goes if the row has a pointer for it, and where the
/// message of an error goes.
fn checked(name: &str, args: usize) -> Option<(&'static [Arg], Reply)> {
    use Arg::{Message, Out, Words};
    let row = lookup_runtime_symbol(name)?;
    let (failure, (params, _)) = (row.fails?, row.signature?);
    let plan: &[Arg] = match params.len().checked_sub(args)? {
        1 => &[Words, Message],
        2 => &[Words, Out, Message],
        _ => return None,
    };
    let width = match name {
        RT_FINCH_UDP_RECEIVE | RT_FINCH_UDP_RECEIVE_MANY => Width::Two,
        _ => Width::One,
    };
    Some((plan, Reply::Checked(failure, width)))
}

#[cfg(test)]
mod tests {
    use finch_abi::ALL_RUNTIME_SYMBOLS;
    use finch_abi::builtins::Scalar;

    use super::*;

    /// A row that says how its call fails gets a checked plan: the words,
    /// then where the result goes if the row has a second pointer for it,
    /// then where the message goes. No other row gets one, and no other row
    /// returns an `I32` and ends in a slot for text.
    #[test]
    fn every_row_that_fails_gets_a_checked_plan() {
        let mut checked = 0;
        for row in ALL_RUNTIME_SYMBOLS {
            let Some((params, results)) = row.signature else {
                assert!(row.fails.is_none(), "{} has no signature", row.name);
                continue;
            };
            let ends_in = |pointers: usize| {
                params.len() > pointers
                    && params
                        .iter()
                        .rev()
                        .take(pointers)
                        .all(|kind| matches!(kind, Scalar::Slot(_) | Scalar::Pointer))
            };
            let message = params.last() == Some(&Scalar::Slot(&Scalar::Buffer));
            let name = row.name;
            let Some(failure) = row.fails else {
                for words in 0..=params.len() {
                    assert!(
                        !matches!(plan(name, words), Some((_, Reply::Checked(..)))),
                        "{name} has a checked plan and no way to fail"
                    );
                }
                assert!(
                    results != [Scalar::I32] || !message,
                    "{name} looks like a checked call and does not say how it fails"
                );
                continue;
            };
            assert_eq!(results, [Scalar::I32], "{name}");
            assert!(message, "{name} needs a slot for the message");
            let planned = |words| match plan(name, words) {
                Some((args, Reply::Checked(found, _))) => {
                    assert_eq!(found, failure, "{name}");
                    Some(args)
                }
                _ => None,
            };
            assert!(
                matches!(planned(params.len() - 1), Some([Arg::Words, Arg::Message])),
                "{name} with a message only"
            );
            if ends_in(2) {
                assert!(
                    matches!(
                        planned(params.len() - 2),
                        Some([Arg::Words, Arg::Out, Arg::Message])
                    ),
                    "{name} with a result and a message"
                );
            }
            // With any other number of words the row does not fit the call.
            assert!(planned(params.len()).is_none(), "{name}");
            assert!(
                params.len() < 3 || planned(params.len() - 3).is_none(),
                "{name}"
            );
            checked += 1;
        }
        assert_eq!(checked, 58, "checked calls in the symbol table");
    }

    /// The runtime gets memory for what a callback takes and returns, and it
    /// has only the tables of the same call to size and release that memory.
    #[test]
    fn a_callback_passes_only_types_that_the_call_describes() {
        let mut callbacks = 0;
        for row in ALL_RUNTIME_SYMBOLS {
            for words in 0..=16 {
                let Some((args, _)) = plan(row.name, words) else {
                    continue;
                };
                let described = |of: Of| {
                    let table =
                        |arg: &Arg| matches!(arg, Arg::Elems(ty) | Arg::Members(ty) if *ty == of);
                    args.iter().any(table)
                };
                for arg in args {
                    let Arg::Callback(_, takes, gives) = arg else {
                        continue;
                    };
                    callbacks += 1;
                    for passed in takes.iter().chain([gives]) {
                        if let Passed::Value(of) | Passed::Optional(of) = passed {
                            assert!(described(*of), "{}: no table for {of:?}", row.name);
                        }
                    }
                }
            }
        }
        assert!(callbacks > 0);
    }
}
