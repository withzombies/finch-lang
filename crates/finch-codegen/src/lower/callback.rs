//! The signature of a function that the runtime calls.
//!
//! The compiler writes such a function, and the runtime calls it through a
//! function pointer type from `finch-abi`. [`signature`] reads the parameters
//! and the result from that type, so both sides have one declaration.

use cranelift_codegen::ir::{Signature, Type, types};
use cranelift_codegen::isa::CallConv;

use super::emit;
use crate::layout::PTR_CLIF_TYPE;

/// A type that one register carries.
trait Word {
    const TYPE: Type;
}

macro_rules! words {
    ($($ty:ty => $register:expr;)+) => {
        $(impl Word for $ty {
            const TYPE: Type = $register;
        })+
    };
}

words! {
    bool => types::I8;
    u8 => types::I8;
    i32 => types::I32;
    u64 => types::I64;
    usize => PTR_CLIF_TYPE;
}

impl<T> Word for *const T {
    const TYPE: Type = PTR_CLIF_TYPE;
}

impl<T> Word for *mut T {
    const TYPE: Type = PTR_CLIF_TYPE;
}

/// What a callback returns: nothing or one word.
trait Reply {
    const TYPES: &'static [Type];
}

impl Reply for () {
    const TYPES: &'static [Type] = &[];
}

impl<T: Word> Reply for T {
    const TYPES: &'static [Type] = &[T::TYPE];
}

/// A pointer to a C function.
pub(crate) trait Callback {
    const PARAMS: &'static [Type];
    const RESULTS: &'static [Type];
}

macro_rules! callbacks {
    ($(($($param:ident),*);)+) => {
        $(
            impl<$($param: Word,)* R: Reply> Callback for unsafe extern "C" fn($($param),*) -> R {
                const PARAMS: &'static [Type] = &[$($param::TYPE),*];
                const RESULTS: &'static [Type] = R::TYPES;
            }
            impl<$($param: Word,)* R: Reply> Callback for extern "C" fn($($param),*) -> R {
                const PARAMS: &'static [Type] = &[$($param::TYPE),*];
                const RESULTS: &'static [Type] = R::TYPES;
            }
            // A callback can take another one.
            impl<$($param,)* R> Word for extern "C" fn($($param),*) -> R {
                const TYPE: Type = PTR_CLIF_TYPE;
            }
        )+
    };
}

callbacks! {
    ();
    (A);
    (A, B);
    (A, B, C);
    (A, B, C, D);
}

/// The signature of a function that the runtime calls as an `F`.
pub(crate) fn signature<F: Callback>(conv: CallConv) -> Signature {
    emit::signature(conv, F::PARAMS, F::RESULTS)
}
