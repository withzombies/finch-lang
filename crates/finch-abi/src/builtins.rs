//! Private declarations shared by semantic checking, MIR and the native ABI.
//!
//! Only a trusted module loader may attach one of these IDs to a declaration.
//! No ID or operation selector is passed at runtime. Every output buffer has
//! one owned reference. The caller retains all input handles until return.
//!
//! The rows are generated from the functions in `finch-rt`. Only an operation
//! that the compiler replaces is written here.

use crate::SupportedTarget;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Type {
    Int,
    UInt,
    Bool,
    Float64,
    Text,
    Bytes,
    Utf16Units,
    Utf32Units,
    Scalars,
    /// The callee can modify a buffer only after an exclusive-access check.
    ExclusiveBytes,
    Tuple(&'static [Type]),
    Optional(&'static Type),
    /// A typed Finch Result with a fixed integer code on failure.
    Fallible(&'static Type),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    Scalar,
    Borrow,
    ExclusiveBorrow,
    Owned,
}

/// What one argument or result of a C function is. Several are the same in
/// a register. The compiler checks each call by these, because nothing else
/// tells an address from a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scalar {
    /// 0 or 1.
    Bool,
    I8,
    I32,
    I64,
    F64,
    /// A string, an array, a dictionary or a set.
    Buffer,
    /// Any counted object. A buffer is one too.
    Object,
    /// The address of memory for values of this kind.
    Slot(&'static Scalar),
    /// The address of the operations of an element, a set or a dictionary:
    /// one of the records in [`crate::collections`].
    Elems,
    Members,
    Entries,
    /// The address of a C function with this many parameters. It can be null
    /// if the function that takes it says so.
    Code(u8),
    /// Any other address. It has no count.
    Pointer,
}

impl Type {
    pub const fn input_ownership(self) -> Ownership {
        match self {
            Type::Text | Type::Bytes | Type::Utf16Units | Type::Utf32Units | Type::Scalars => {
                Ownership::Borrow
            }
            Type::ExclusiveBytes => Ownership::ExclusiveBorrow,
            Type::Optional(t) | Type::Fallible(t) => t.input_ownership(),
            Type::Tuple(_) => Ownership::Borrow,
            _ => Ownership::Scalar,
        }
    }

    pub const fn output_ownership(self) -> Ownership {
        match self.input_ownership() {
            Ownership::Scalar => Ownership::Scalar,
            _ => Ownership::Owned,
        }
    }

    /// Flatten a typed argument or the payload of a multi-output operation.
    pub fn flatten(self, slots: &mut Vec<Scalar>) {
        match self {
            Type::Int | Type::UInt => slots.push(Scalar::I64),
            Type::Bool => slots.push(Scalar::I8),
            Type::Float64 => slots.push(Scalar::F64),
            Type::Text
            | Type::Bytes
            | Type::ExclusiveBytes
            | Type::Utf16Units
            | Type::Utf32Units
            | Type::Scalars => slots.push(Scalar::Object),
            Type::Optional(t) | Type::Fallible(t) => {
                slots.push(Scalar::I8);
                t.flatten(slots);
            }
            Type::Tuple(fields) => {
                for field in fields {
                    field.flatten(slots);
                }
            }
        }
    }
}

/// No implicit effect summary. A new operation must specify its contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effects {
    /// Bounded scalar work, with no allocation, callback or suspension.
    Pure,
    /// Work scales with the input and may allocate temporary or output buffers.
    Allocate,
    /// May block a worker or suspend the caller while an owned job runs.
    Blocking,
    /// Consumes an existing resource. May block, but must still release
    /// the resource if cancellation arrives before the call begins.
    Release,
    /// Returns an ordinary owned result after an interruptible wait. Check
    /// cancellation after taking ownership and before resuming Finch code.
    /// Never use this for an acquisition whose cleanup is not yet armed.
    Wait,
    /// Parks the current task. The first Int result is -1 on cancellation
    /// with all other slots empty, and nonnegative on normal completion.
    Suspend,
    /// Bounded, non-suspending disposal of an already acquired resource.
    Cleanup,
}

impl Effects {
    /// A committed grant must have cleanup armed before any of these calls.
    /// This is independent of cancellation polling. A release can block
    /// even though it must run when cancellation is already pending.
    pub const fn may_block_or_suspend(self) -> bool {
        match self {
            Self::Blocking | Self::Release | Self::Wait | Self::Suspend => true,
            Self::Pure | Self::Allocate | Self::Cleanup => false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Parameter {
    pub label: Option<&'static str>,
    pub ty: Type,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lowering {
    /// Private runtime declaration, linked by its exact source name.
    Runtime,
    /// Optional acceleration of the public Finch body on supported targets.
    Popcount,
    /// The index of the packed files that the literal argument names, in the
    /// list that the program gives the runtime. No call happens.
    PackedFiles,
}

impl Lowering {
    /// Whether the compiler declares it. The others have a body in Finch.
    pub const fn is_declared(self) -> bool {
        !matches!(self, Self::Popcount)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Builtin {
    pub lowering: Lowering,
    pub id: BuiltinId,
    pub symbol: &'static str,
    pub modules: &'static [&'static str],
    pub params: &'static [Parameter],
    pub result: Type,
    pub effects: Effects,
    /// Does the function look up its caller to name the line in a message?
    /// See [`crate::traps::names_caller`].
    pub names_caller: bool,
    pub targets: &'static [SupportedTarget],
}

impl Builtin {
    /// Scalar results return directly. Optional and Result return an i8
    /// presence flag or status respectively. Tuples return via output
    /// pointers. Each field gets its own slot, with no native Rust layout.
    /// The address of a flag is one of a byte, which no kind names.
    pub fn signature(self) -> (Vec<Scalar>, Vec<Scalar>) {
        let mut args = Vec::new();
        for p in self.params {
            p.ty.flatten(&mut args);
        }
        let slot = |value: &Scalar| match value {
            Scalar::I64 => Scalar::Slot(&Scalar::I64),
            Scalar::F64 => Scalar::Slot(&Scalar::F64),
            Scalar::Object => Scalar::Slot(&Scalar::Object),
            _ => Scalar::Pointer,
        };
        let mut outputs = Vec::new();
        self.result.flatten(&mut outputs);
        match self.result {
            Type::Optional(_) | Type::Fallible(_) => {
                args.extend(outputs.iter().skip(1).map(slot));
                outputs.truncate(1);
            }
            Type::Tuple(_) => {
                args.extend(outputs.iter().map(slot));
                outputs.clear();
            }
            _ => {}
        }
        (args, outputs)
    }
}

macro_rules! registry {
    ($($name:ident [$($module:literal),+] ($($arg:ident $(($of:expr))? $(as $label:ident)?),*) -> $result:expr, $effects:ident $(+ $flag:ident)? $(, $lowering:ident)?;)+) => {
        #[allow(non_camel_case_types)]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[repr(usize)]
        pub enum BuiltinId { $($name,)+ }

        pub const ALL: &[Builtin] = &[$(Builtin {
            id: BuiltinId::$name,
            symbol: stringify!($name),
            modules: &[$($module),+],
            params: &[$(Parameter {
                label: registry!(@label $($label)?),
                ty: $arg $(($of))?,
            }),*],
            result: $result,
            effects: Effects::$effects,
            names_caller: registry!(@flag $($flag)?),
            lowering: registry!(@lowering $($lowering)?),
            targets: &SupportedTarget::ALL,
        },)+];

        impl BuiltinId {
            pub fn declaration(self) -> &'static Builtin {
                &ALL[self as usize]
            }
        }

        /// Used by native linkage and diagnostics only. User source lookup
        /// goes through ordinary declaration resolution.
        pub fn lookup_symbol(name: &str) -> Option<&'static Builtin> {
            match name {
                $(stringify!($name) => {
                    let decl = BuiltinId::$name.declaration();
                    (decl.lowering == Lowering::Runtime).then_some(decl)
                },)+
                _ => None,
            }
        }
    };
    (@lowering $name:ident) => { Lowering::$name };
    (@lowering) => { Lowering::Runtime };
    (@label $name:ident) => { Some(stringify!($name)) };
    (@label) => { None };
    (@flag names_caller) => { true };
    (@flag) => { false };
}

use Type::*;

#[macro_use]
#[rustfmt::skip]
mod exported;

// The compiler replaces these, so the runtime has no function for them. The
// function in `finch-rt` is the definition of every other row.
with_exported! {
    registry! {
        countOnes ["bits"] (UInt) -> Int, Pure, Popcount;
        rt_fs_packed_table ["fs"] (Text) -> Int, Pure, PackedFiles;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_hash_uses_the_private_hmac_operation() {
        assert_eq!(BuiltinId::rt_hash_hmac.declaration().modules, &["hash"]);
    }

    #[test]
    fn unique_private_names_and_complete_target_signatures() {
        let mut names = std::collections::HashSet::new();
        for entry in ALL {
            assert!(names.insert(entry.symbol));
            assert!(crate::lookup_runtime_symbol(entry.symbol).is_none());
            let expected = (entry.lowering == Lowering::Runtime).then_some(entry.id);
            assert_eq!(lookup_symbol(entry.symbol).map(|d| d.id), expected);
            assert_eq!(entry.id.declaration().symbol, entry.symbol);
            for target in SupportedTarget::ALL {
                assert!(entry.targets.contains(&target));
            }
        }
        for operation in [
            "bignum_op",
            "bignum_str_op",
            "math_unary",
            "math_binary",
            "fs_op",
            "datetime_tz_info",
            "tls_io",
            "process_child_io",
            "process_env_op",
        ] {
            for prefix in ["rt_", "__rt_", "rt_batt_"] {
                let old = format!("{prefix}{operation}");
                assert!(lookup_symbol(&old).is_none(), "retired dispatcher {old}");
                assert!(
                    crate::lookup_runtime_symbol(&old).is_none(),
                    "retired export {old}"
                );
            }
        }
        assert_eq!(
            BuiltinId::rt_bignum_parse_radix.declaration().signature(),
            (
                vec![Scalar::Object, Scalar::I64, Scalar::Slot(&Scalar::Object)],
                vec![Scalar::I8]
            )
        );
    }
}
