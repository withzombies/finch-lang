//! The C shape of a runtime function, read from its Rust type.
//!
//! `shape!(3; rt_array_get)` coerces the function to a C function pointer of
//! three parameters. That compiles only for a function of this arity whose
//! parameter and result types have a scalar kind, and the kinds come from the
//! types, so a test that compares them with a row of the compiler's tables
//! writes no signature of its own.

use finch_abi::builtins::Scalar;

/// A Rust type that one C argument or result carries.
pub trait CScalar {
    const KIND: Scalar;
}

macro_rules! kinds {
    ($($kind:ident: $($ty:ty),+;)+) => {
        $($(impl CScalar for $ty {
            const KIND: Scalar = Scalar::$kind;
        })+)+
    };
}

kinds! {
    I64: i64, u64, isize, usize;
    I32: i32, u32;
    // A boolean, a byte and an enum with `repr(u8)`.
    I8: u8, bool, finch_abi::tbb::SiblingAdmission;
    F64: f64;
}

impl<T: ?Sized> CScalar for *const T {
    const KIND: Scalar = Scalar::Pointer;
}

impl<T: ?Sized> CScalar for *mut T {
    const KIND: Scalar = Scalar::Pointer;
}

impl<T: ?Sized> CScalar for &T {
    const KIND: Scalar = Scalar::Pointer;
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
        vec![T::KIND]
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
            // A callback is a pointer, and so is an optional one.
            impl<$($arg,)* R> CScalar for unsafe extern "C" fn($($arg),*) -> R {
                const KIND: Scalar = Scalar::Pointer;
            }
            impl<$($arg,)* R> CScalar for extern "C" fn($($arg),*) -> R {
                const KIND: Scalar = Scalar::Pointer;
            }
            impl<$($arg,)* R> CScalar for Option<unsafe extern "C" fn($($arg),*) -> R> {
                const KIND: Scalar = Scalar::Pointer;
            }
            impl<$($arg,)* R> CScalar for Option<extern "C" fn($($arg),*) -> R> {
                const KIND: Scalar = Scalar::Pointer;
            }

            impl<$($arg: CScalar,)* R: CResult> CFunction for unsafe extern "C" fn($($arg),*) -> R {
                fn shape(self) -> Shape {
                    Shape {
                        params: vec![$($arg::KIND),*],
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
        $crate::abi_shape::of::<unsafe extern "C" fn() -> _>($function)
    };
    (1; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_) -> _>($function)
    };
    (2; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _) -> _>($function)
    };
    (3; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _) -> _>($function)
    };
    (4; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _) -> _>($function)
    };
    (5; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _, _) -> _>($function)
    };
    (6; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _, _, _) -> _>($function)
    };
    (7; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _) -> _>($function)
    };
    (8; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _) -> _>($function)
    };
    (9; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _, _) -> _>($function)
    };
    (10; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _, _, _) -> _>($function)
    };
    (11; $function:expr) => {
        $crate::abi_shape::of::<unsafe extern "C" fn(_, _, _, _, _, _, _, _, _, _, _) -> _>(
            $function,
        )
    };
}
