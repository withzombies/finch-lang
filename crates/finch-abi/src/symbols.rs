//! The runtime functions that compiled code calls, one row for each.
//!
//! A row gives the C name, the signature and the effects. MIR lowering, ARC,
//! codegen, the interpreter and the runtime all read them from here. The rows
//! of the exported functions are generated from `finch-rt`. Only an operation
//! without a function is written here.

use crate::builtins::Scalar::{
    self, Bool, Buffer, Code, Elems, Entries, F64, I8, I32, I64, Members, Object, Pointer as Ptr,
    Slot,
};
use crate::status::Failure::{self, Io, Syntax, Tag, UnknownKey};

/// The signature and effects of one runtime function.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeSymbol {
    pub name: &'static str,
    /// Parameters and results in the C calling convention. An inline
    /// operation has none.
    pub signature: Option<(&'static [Scalar], &'static [Scalar])>,
    /// May the call park the task?
    pub parks: bool,
    /// Does a cancelled call return a refusal? The caller then has no
    /// cancellation edge.
    pub refuses: bool,
    /// The argument whose claim passes from the caller to the runtime. A
    /// collection or string without another owner is edited in place and
    /// otherwise released after making a copy.
    pub takes: Option<usize>,
    /// For a checked call, how the code of a failure selects the case of the
    /// error. Such a call returns [`crate::status::CHECKED_CALL_OK`] or a
    /// code, and its last parameter is where the message of the error goes.
    /// Before that comes where the value of `.ok` goes, if it has one.
    pub fails: Option<Failure>,
    /// Does the function find a mistake itself and look up its caller to name
    /// the line? A function that calls it lists its return addresses in the
    /// table of [`crate::traps`].
    pub names_caller: bool,
}

impl RuntimeSymbol {
    const fn new(
        name: &'static str,
        signature: Option<(&'static [Scalar], &'static [Scalar])>,
    ) -> Self {
        Self {
            name,
            signature,
            parks: false,
            refuses: false,
            takes: None,
            fails: None,
            names_caller: false,
        }
    }

    const fn names_caller(mut self) -> Self {
        self.names_caller = true;
        self
    }

    const fn parks(mut self) -> Self {
        self.parks = true;
        self
    }

    const fn refuses(mut self) -> Self {
        self.refuses = true;
        self
    }

    const fn takes(mut self, argument: usize) -> Self {
        self.takes = Some(argument);
        self
    }

    const fn fails(mut self, failure: Failure) -> Self {
        self.fails = Some(failure);
        self
    }
}

macro_rules! runtime_symbols {
    ($(#[$about:meta])* $list:ident, $find:ident;
        $($(#[$doc:meta])* $symbol:ident $(($($param:ident $(($of:expr))?),*) $(-> $result:ident $(($to:expr))?)?)?
            = $name:expr $(, $effect:ident $(($fact:expr))?)*;)+
    ) => {
        $($(#[$doc])* pub const $symbol: &str = $name;)+

        $(#[$about])*
        pub const $list: &[RuntimeSymbol] = &[$(
            RuntimeSymbol::new($symbol, runtime_symbols!(@signature $(($($param $(($of))?),*) $(-> $result $(($to))?)?)?))
                $(.$effect($($fact)?))*,
        )+];

        pub(super) fn $find(name: &str) -> Option<&'static RuntimeSymbol> {
            #[allow(non_camel_case_types, clippy::upper_case_acronyms)]
            enum Row { $($symbol,)+ }
            let row = match name {
                $($symbol => Row::$symbol,)+
                _ => return None,
            };
            $list.get(row as usize)
        }
    };
    (@signature ($($param:ident $(($of:expr))?),*) $(-> $result:ident $(($to:expr))?)?) => {
        Some((&[$($param $(($of))?),*], &[$($result $(($to))?)?]))
    };
    (@signature) => { None };
}

// The function in `finch-rt` is the definition of a row. Its signature and its
// attribute say everything that stands here.
#[rustfmt::skip]
mod exported;
use exported::exported;
pub use exported::*;

// These have no function in the runtime, so they are written by hand.
runtime_symbols! {
    /// Operations that MIR writes as runtime calls and codegen expands into
    /// calls of other rows. A program imports none of them and a runtime
    /// archive need not export them.
    INLINE_RUNTIME_SYMBOLS, inline;

    /// A child task, with or without a result.
    RT_SCOPE_SPAWN = "rt_scope_spawn", parks;
    /// Claim a child and wait for its result.
    RT_TASK_JOIN = "rt_task_join", parks;
    /// A body with a deadline and its three exits.
    RT_SCOPE_WITH_TIMEOUT = "rt_scope_with_timeout", parks;
    /// Start a service from its factory closure.
    RT_SERVICE_SERVE = "rt_service_serve", parks;
    /// Run a closure on the state of a service.
    RT_SERVICE_CALL = "rt_service_call", parks;
    /// Box the error of a child, argument 1, and give it to the scope.
    RT_SCOPE_SIGNAL_ERR = "rt_scope_signal_err", takes(1);
    /// Codegen expands this into a read of the boxed error.
    RT_UNPACK_PAR_ERR = "rt_unpack_par_err";
    /// Codegen passes the two halves of the closure to
    /// [`RT_TEST_AFTERWARDS_CLOSURE`].
    RT_TEST_AFTERWARDS = "rt_test_afterwards";
}

/// Private file in which a test program records what became of its case. The
/// format is in [`crate::test_case`].
pub const TEST_CASE_PROGRESS_ENV: &str = "FINCH_INTERNAL_TEST_CASE_PROGRESS";
/// The number of the case that a test program runs, from one on. Without it the
/// program runs all of them.
pub const TEST_CASE_INDEX_ENV: &str = "FINCH_INTERNAL_TEST_CASE_INDEX";
/// The file with the [`crate::draws::Plan`] of a test that draws values. Without
/// it the program makes all tries with the usual seed.
pub const TEST_DRAWS_ENV: &str = "FINCH_INTERNAL_TEST_DRAWS";
/// Present if the tasks of a test program run on one thread. Several would lose
/// counts of [`TEST_COUNTS`].
pub const TEST_ONE_WORKER_ENV: &str = "FINCH_INTERNAL_TEST_ONE_WORKER";
/// What a program with changes does about them, as a [`crate::changes::ChangeRun`].
pub const TEST_CHANGE_ENV: &str = "FINCH_INTERNAL_TEST_CHANGE";

/// The declaration of a runtime function or inline pseudo-operation.
pub fn lookup_runtime_symbol(name: &str) -> Option<&'static RuntimeSymbol> {
    exported(name).or_else(|| inline(name))
}

/// Does codegen expand this operation in place of importing a function?
pub fn is_inline(name: &str) -> bool {
    inline(name).is_some()
}

/// Does the claim on this argument pass to the runtime?
pub fn takes_argument(name: &str, index: usize) -> bool {
    lookup_runtime_symbol(name).is_some_and(|symbol| symbol.takes == Some(index))
}

/// The runtime descriptor of a string, which the text literals of a program
/// name in their header.
pub const STRING_DESCRIPTOR: &str = "rt_string_type_desc";

/// The runtime's [`COUNTERS`](crate::counts::COUNTERS) bytes, which only a program
/// for `finch fuzz` changes.
pub const TEST_COUNTS: &str = "rt_test_counts";

/// Does this call edit or release the collection or string in argument 0?
pub fn consumes_first_argument(name: &str) -> bool {
    takes_argument(name, 0)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    #[test]
    fn all_runtime_symbols_are_unique_and_well_formed() {
        let mut seen = HashSet::new();
        for sym in ALL_RUNTIME_SYMBOLS.iter().chain(INLINE_RUNTIME_SYMBOLS) {
            assert!(
                sym.name.starts_with("rt_"),
                "symbol `{}` must start with `rt_`",
                sym.name
            );
            assert!(
                sym.name
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "symbol `{}` contains invalid identifier characters",
                sym.name
            );
            assert!(
                seen.insert(sym.name),
                "duplicate runtime symbol `{}`",
                sym.name
            );
        }
        assert!(lookup_runtime_symbol("rt_file_open").is_none());
    }

    /// An inline operation is found by name, is never in the list a runtime
    /// archive has to export and has no C signature. Every exported function
    /// has one.
    #[test]
    fn inline_operations_are_apart_from_the_exported_functions() {
        let inline = [
            RT_SCOPE_SPAWN,
            RT_TASK_JOIN,
            RT_SCOPE_WITH_TIMEOUT,
            RT_SERVICE_SERVE,
            RT_SERVICE_CALL,
            RT_SCOPE_SIGNAL_ERR,
            RT_UNPACK_PAR_ERR,
            RT_TEST_AFTERWARDS,
        ];
        let listed: Vec<_> = INLINE_RUNTIME_SYMBOLS.iter().map(|sym| sym.name).collect();
        assert_eq!(listed, inline);
        for sym in INLINE_RUNTIME_SYMBOLS {
            assert!(is_inline(sym.name), "{}", sym.name);
            assert!(sym.signature.is_none(), "{}", sym.name);
            assert!(lookup_runtime_symbol(sym.name).is_some(), "{}", sym.name);
            // The two that move an error and the note of a cleanup action never wait.
            let stays = [RT_SCOPE_SIGNAL_ERR, RT_UNPACK_PAR_ERR, RT_TEST_AFTERWARDS];
            assert_eq!(sym.parks, !stays.contains(&sym.name), "{}", sym.name);
        }
        for sym in ALL_RUNTIME_SYMBOLS {
            assert!(sym.signature.is_some(), "{}", sym.name);
            assert!(!is_inline(sym.name), "{}", sym.name);
        }
    }

    #[test]
    fn required_core_symbols_are_registered() {
        let required = [
            RT_PRINT_I64,
            RT_PRINT_STR,
            RT_PRINT_BOOL,
            RT_ASSERT_FAIL,
            RT_ALLOC_OBJ,
            RT_RC_INC,
            RT_RC_DEC,
            RT_RC_IS_UNIQUE,
            RT_MAKE_SHARED,
            RT_FLUSH_SUSPECTS,
            RT_WEAK_STORE,
            RT_WEAK_LOAD,
            RT_WEAK_CLEAR,
            RT_RUNTIME_MAIN,
            RT_STACK_REMAINING,
            RT_STACK_STOPS,
            RT_STACK_CALL,
            RT_POLL_WORD,
            RT_POLL_CHECK,
            RT_SCOPE_BEGIN,
            RT_SCOPE_SPAWN,
            RT_TASK_JOIN,
            RT_SCOPE_SIGNAL_ERR,
            RT_SCOPE_CANCEL,
            RT_SCOPE_DRAIN,
            RT_SCOPED_MASK_SET,
            RT_FFI_CALL,
            RT_FFI_CALL_ASYNC,
            RT_RUST_TIMER_AFTER,
            RT_RUST_TIMER_CANCEL,
            RT_RUST_SUBMIT,
            RT_FFI_CALL_JOINED,
            RT_KEY_HASH_STRING,
            RT_KEY_EQ_STRING,
            RT_FINCH_FILE_OPEN,
            RT_CODEC_PARSE_JSON,
        ];
        for name in required {
            assert!(
                lookup_runtime_symbol(name).is_some(),
                "missing required runtime symbol `{name}`"
            );
        }

        // Exit-action invariants: unlock/release/mask helpers must not park.
        assert!(!lookup_runtime_symbol(RT_MUTEX_UNLOCK).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_SEMAPHORE_RELEASE).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_SCOPED_MASK_SET).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_KEY_CALLBACK_SET).unwrap().parks);
        assert!(!lookup_runtime_symbol(RT_RC_DEC).unwrap().parks);

        // Blocking/parking invariants: join, drain, mutex lock, socket read may park.
        assert!(lookup_runtime_symbol(RT_TASK_JOIN).unwrap().parks);
        assert!(lookup_runtime_symbol(RT_SCOPE_DRAIN).unwrap().parks);
        assert!(lookup_runtime_symbol(RT_MUTEX_LOCK).unwrap().parks);
        assert!(lookup_runtime_symbol(RT_FINCH_SOCKET_READ).unwrap().parks);
    }
}
