//! The C shape of a runtime function, read from its Rust type.
//!
//! `shape!(3; rt_array_get)` coerces the function to a C function pointer of
//! three parameters. That compiles only for a function of this arity whose
//! parameter and result types have a scalar kind, and the kinds come from the
//! types, so a test that compares them with a row of the compiler's tables
//! writes no signature of its own.

use finch_abi::builtins::Scalar;
use finch_abi::collections::{DictOps, ElemOps, SetOps};
use finch_abi::{BufferHeader, ObjHeader};
use finch_rt::sync::RtMutex;
use std::any::TypeId;

/// A Rust type that one C argument or result carries.
pub trait CScalar {
    fn kind() -> Scalar;
}

/// What an address of a `T` is. A type that is missing here is an address of
/// nothing in particular, and then the row of its function differs.
fn address_of<T: 'static>() -> Scalar {
    macro_rules! find {
        ($($($ty:ty),+ => $kind:expr;)+) => {
            [$($((TypeId::of::<$ty>(), $kind),)+)+]
        };
    }
    let known = find! {
        BufferHeader => Scalar::Buffer;
        ObjHeader, RtMutex => Scalar::Object;
        *mut BufferHeader => Scalar::Slot(&Scalar::Buffer);
        *mut ObjHeader, *mut RtMutex => Scalar::Slot(&Scalar::Object);
        i64, u64, isize, usize => Scalar::Slot(&Scalar::I64);
        i32, u32 => Scalar::Slot(&Scalar::I32);
        bool => Scalar::Slot(&Scalar::Bool);
        f64 => Scalar::Slot(&Scalar::F64);
        ElemOps => Scalar::Elems;
        SetOps => Scalar::Members;
        DictOps => Scalar::Entries;
    };
    let found = known.iter().find(|(id, _)| *id == TypeId::of::<T>());
    found.map_or(Scalar::Pointer, |(_, kind)| *kind)
}

macro_rules! kinds {
    ($($kind:ident: $($ty:ty),+;)+) => {
        $($(impl CScalar for $ty {
            fn kind() -> Scalar {
                Scalar::$kind
            }
        })+)+
    };
}

kinds! {
    I64: i64, u64, isize, usize;
    I32: i32, u32;
    Bool: bool;
    // A byte and an enum with `repr(u8)`.
    I8: u8, finch_abi::tbb::SiblingAdmission;
    F64: f64;
}

// A pointer to a slice or a trait object is two words, so `T` has a size.
impl<T: 'static> CScalar for *const T {
    fn kind() -> Scalar {
        address_of::<T>()
    }
}

impl<T: 'static> CScalar for *mut T {
    fn kind() -> Scalar {
        address_of::<T>()
    }
}

impl<T: 'static> CScalar for &T {
    fn kind() -> Scalar {
        address_of::<T>()
    }
}

/// What a C function returns.
pub trait CResult {
    fn results() -> Vec<Scalar>;
}

impl CResult for () {
    fn results() -> Vec<Scalar> {
        Vec::new()
    }
}

impl<T: CScalar> CResult for T {
    fn results() -> Vec<Scalar> {
        vec![T::kind()]
    }
}

/// Names `!`, which a function that stops the program returns.
pub trait Returns {
    type Out;
}

impl<R> Returns for fn() -> R {
    type Out = R;
}

impl CResult for <fn() -> ! as Returns>::Out {
    fn results() -> Vec<Scalar> {
        Vec::new()
    }
}

/// The parameters, the results and the address of one function.
#[derive(Debug)]
pub struct Shape {
    pub params: Vec<Scalar>,
    pub results: Vec<Scalar>,
    pub address: usize,
}

impl Shape {
    pub fn signature(&self) -> (Vec<Scalar>, Vec<Scalar>) {
        (self.params.clone(), self.results.clone())
    }
}

/// A C function pointer whose parameters and result have scalar kinds.
pub trait CFunction {
    fn shape(self) -> Shape;
}

/// Passing a function coerces it, safe or unsafe, to the pointer type `F`.
pub fn of<F: CFunction>(function: F) -> Shape {
    function.shape()
}

macro_rules! arities {
    ($(($($arg:ident),*);)+) => {
        $(
            // An optional callback is one that can be null.
            impl<$($arg,)* R> CScalar for unsafe extern "C" fn($($arg),*) -> R {
                fn kind() -> Scalar {
                    Scalar::Code(<[&str]>::len(&[$(stringify!($arg)),*]) as u8)
                }
            }
            impl<$($arg,)* R> CScalar for extern "C" fn($($arg),*) -> R {
                fn kind() -> Scalar {
                    Scalar::Code(<[&str]>::len(&[$(stringify!($arg)),*]) as u8)
                }
            }
            impl<$($arg,)* R> CScalar for Option<unsafe extern "C" fn($($arg),*) -> R> {
                fn kind() -> Scalar {
                    Scalar::Code(<[&str]>::len(&[$(stringify!($arg)),*]) as u8)
                }
            }
            impl<$($arg,)* R> CScalar for Option<extern "C" fn($($arg),*) -> R> {
                fn kind() -> Scalar {
                    Scalar::Code(<[&str]>::len(&[$(stringify!($arg)),*]) as u8)
                }
            }

            impl<$($arg: CScalar,)* R: CResult> CFunction for unsafe extern "C" fn($($arg),*) -> R {
                fn shape(self) -> Shape {
                    Shape {
                        params: vec![$($arg::kind()),*],
                        results: R::results(),
                        address: self as usize,
                    }
                }
            }
        )+
    };
}

arities! {
    ();
    (A);
    (A, B);
    (A, B, C);
    (A, B, C, D);
    (A, B, C, D, E);
    (A, B, C, D, E, F);
    (A, B, C, D, E, F, G);
    (A, B, C, D, E, F, G, H);
    (A, B, C, D, E, F, G, H, I);
    (A, B, C, D, E, F, G, H, I, J);
    (A, B, C, D, E, F, G, H, I, J, K);
}

/// The shape of a function with this many parameters.
macro_rules! shape {
    (0; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn() -> _>($function)
    };
    (1; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_) -> _>($function)
    };
    (2; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _) -> _>($function)
    };
    (3; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _) -> _>($function)
    };
    (4; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _) -> _>($function)
    };
    (5; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _, _) -> _>($function)
    };
    (6; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _, _, _) -> _>($function)
    };
    (7; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _) -> _>($function)
    };
    (8; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _) -> _>($function)
    };
    (9; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _, _) -> _>($function)
    };
    (10; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _, _, _) -> _>($function)
    };
    (11; $function:expr) => {
        $crate::shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _, _, _, _) -> _>($function)
    };
}
