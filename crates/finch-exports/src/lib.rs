//! What the compiler has to know about an exported function of `finch-rt` and
//! its signature cannot say.
//!
//! Both attributes leave the function as it is. The generator in `tests/`
//! reads them, together with the signature, and writes the tables in
//! `finch-abi`. It refuses a word that it does not know.
//!
//! An exported function without an attribute is a runtime function that never
//! waits, takes no claim and cannot fail.

use proc_macro::TokenStream;

/// A function that generated code calls by itself, a row of
/// `finch_abi::symbols`. The fields of `RuntimeSymbol` explain the words.
///
/// ```text
/// #[runtime(parks, refuses, takes(0), fails(Io), names_caller)]
/// ```
#[proc_macro_attribute]
pub fn runtime(_facts: TokenStream, function: TokenStream) -> TokenStream {
    function
}

/// A function that modules of the standard library call by its name, a row of
/// `finch_abi::builtins`. First come the modules, then one of the `Effects`.
/// `labels` names the parameters that have a label in Finch.
///
/// ```text
/// #[builtin("fs", "tempfile", Blocking, names_caller, labels(at, little))]
/// ```
#[proc_macro_attribute]
pub fn builtin(_facts: TokenStream, function: TokenStream) -> TokenStream {
    function
}
