//! Calls of runtime functions and builtins against the tables in `finch-abi`.
//!
//! The rows come from the Rust functions, so a call that agrees with its row
//! agrees with the function that runs. Nothing after this would notice a
//! wrong kind: an address, an `Int` and a string are the same register to
//! Cranelift. What codegen adds to a call comes from its [`plan`].
//!
//! An inline operation has no row. Codegen expands it into calls of other
//! rows, and Cranelift checks their number and width. `check_publication`
//! compares what a task or a service receives with its callback.

use std::borrow::Cow;

use finch_abi::builtins::{BuiltinId, Scalar, Type};
use finch_abi::symbols::{RuntimeSymbol, is_inline, lookup_runtime_symbol};

use crate::ir::{MirCallee, MirFunction, MirModule, MirType, Operand, Place};
use crate::pretty::format_type;
use crate::runtime_plan::{Arg, Of, Passed, Reply, is_leaf, plan};

use super::compatible_value;

type Check = Result<(), String>;

/// The types of a call: its arguments and its destination, if it has one.
struct Call<'a> {
    module: &'a MirModule,
    args: Vec<Cow<'a, MirType>>,
    dest: Option<&'a MirType>,
    /// Does the call name an exit for an error or for cancellation?
    leaves: bool,
}

pub(super) fn check(
    module: &MirModule,
    func: &MirFunction,
    callee: &MirCallee,
    args: &[Operand],
    dest: Option<&Place>,
    leaves: bool,
) -> Check {
    if !matches!(callee, MirCallee::Runtime(_) | MirCallee::Builtin(_)) {
        return Ok(());
    }
    let ty = |arg: &Operand| match arg {
        Operand::Const(value) => Some(Cow::Owned(value.ty())),
        Operand::Copy(place) | Operand::Move(place) => {
            module.place_ty_ref(func, place).map(Cow::Borrowed)
        }
    };
    let call = Call {
        module,
        args: args
            .iter()
            .map(ty)
            .collect::<Option<_>>()
            .ok_or("an argument has no type")?,
        dest: dest.and_then(|place| module.place_ty_ref(func, place)),
        leaves,
    };
    match callee {
        MirCallee::Builtin(id) => call.builtin(*id),
        MirCallee::Runtime(name) if is_inline(name) => Ok(()),
        MirCallee::Runtime(name) => {
            let row = lookup_runtime_symbol(name);
            let row = row.ok_or_else(|| format!("unknown runtime operation {name}"))?;
            call.runtime(row)
                .map_err(|message| format!("call of `{name}`: {message}"))
        }
        _ => Ok(()),
    }
}

/// Is a value of this MIR type what the C function takes or returns there?
/// Any other address than a counted object is a [`MirType::RawPtr`].
fn is_kind(module: &MirModule, kind: Scalar, ty: &MirType) -> bool {
    let int = |width: u8| matches!(ty, MirType::Int { bits, .. } if *bits == width);
    let counted = |id| module.opaque_def(id).is_some_and(|def| def.needs_arc);
    match kind {
        Scalar::Bool => *ty == MirType::Bool,
        Scalar::I8 => int(8),
        Scalar::I32 => int(32),
        Scalar::I64 => int(64),
        Scalar::F64 => *ty == MirType::Float64,
        Scalar::Buffer => matches!(
            ty,
            MirType::String | MirType::Array(_) | MirType::Dict(..) | MirType::Set(_)
        ),
        Scalar::Object => match ty {
            MirType::Class(_) | MirType::Stream(_) => true,
            MirType::OpaqueHandle(id) => counted(*id),
            _ => is_kind(module, Scalar::Buffer, ty),
        },
        Scalar::Slot(_)
        | Scalar::Elems
        | Scalar::Members
        | Scalar::Entries
        | Scalar::Code(_)
        | Scalar::Pointer => match ty {
            MirType::RawPtr | MirType::FnPtr { .. } => true,
            MirType::OpaqueHandle(id) => !counted(*id),
            _ => false,
        },
    }
}

/// Can memory at this argument hold a value of the type? An address of
/// nothing in particular says no more than that it is one.
fn is_slot(module: &MirModule, kind: Scalar, ty: &MirType) -> bool {
    match kind {
        Scalar::Slot(value) => is_kind(module, *value, ty),
        Scalar::Pointer => true,
        _ => false,
    }
}

/// Does a MIR type hold what the declaration of a builtin says?
fn holds(module: &MirModule, expected: Type, actual: &MirType) -> bool {
    match (expected, actual) {
        (Type::Tuple(parts), MirType::Tuple(fields)) => {
            parts.len() == fields.len()
                && (parts.iter().zip(fields)).all(|(part, field)| holds(module, *part, field))
        }
        (Type::Optional(inner), MirType::Enum(id)) => {
            let payload = module.optional_payload(*id);
            payload.is_some_and(|payload| holds(module, *inner, payload))
        }
        // The runtime reports a failure as a code.
        (Type::Fallible(inner), MirType::Enum(id)) => module
            .result_parts(*id)
            .is_some_and(|(ok, err)| *err == MirType::i64() && holds(module, *inner, ok)),
        _ => is_leaf(expected, actual),
    }
}

impl Call<'_> {
    fn name(&self, ty: &MirType) -> String {
        format_type(self.module, ty)
    }

    fn builtin(&self, id: BuiltinId) -> Check {
        let row = id.declaration();
        let (name, params) = (row.symbol, row.params);
        if params.len() != self.args.len() {
            let given = self.args.len();
            return Err(format!(
                "{given} arguments for `{name}`, which takes {}",
                params.len()
            ));
        }
        for (index, (param, ty)) in params.iter().zip(&self.args).enumerate() {
            if !holds(self.module, param.ty, ty) {
                return Err(format!(
                    "argument {index} of `{name}` is a {:?}, not `{}`",
                    param.ty,
                    self.name(ty)
                ));
            }
        }
        match self.dest {
            Some(ty) if !holds(self.module, row.result, ty) => {
                let ty = self.name(ty);
                Err(format!("`{name}` returns a {:?}, not `{ty}`", row.result))
            }
            _ => Ok(()),
        }
    }

    fn runtime(&self, row: &RuntimeSymbol) -> Check {
        let (params, results) = row.signature.ok_or("the function has no signature")?;
        let given = self.args.len();
        let (plan, reply) =
            plan(row.name, given).unwrap_or((const { &[Arg::Words] }, Reply::Value));
        let mut params = Params {
            left: params.iter(),
            given,
        };
        // One bit for each argument of the call that the plan passes on.
        let mut passed = 0_u64;
        for arg in plan {
            let indices = match *arg {
                Arg::Words => 0..given,
                Arg::Word(index)
                | Arg::Address(index)
                | Arg::Data(index)
                | Arg::Cell(index)
                | Arg::Source(index)
                | Arg::Body(index)
                | Arg::Callback(index, ..) => index..index + 1,
                _ => {
                    self.added(*arg, reply, &mut params)?;
                    continue;
                }
            };
            for index in indices {
                self.given(*arg, index, &mut params)?;
                passed |= 1_u64.checked_shl(index as u32).unwrap_or(0);
            }
        }
        if passed.count_ones() as usize != given {
            return Err(format!("the function does not receive all {given} values"));
        }
        if params.left.next().is_some() {
            return Err(format!("the function takes more arguments, found {given}"));
        }
        self.reply(reply, results.first().copied())?;
        self.written(plan, reply)
    }

    /// An argument of the call, in the form in which the runtime gets it.
    fn given(&self, arg: Arg, index: usize, params: &mut Params) -> Check {
        let ty: &MirType = self
            .args
            .get(index)
            .ok_or_else(|| format!("argument {index} is missing"))?;
        let param = params.take()?;
        let fits = match arg {
            Arg::Address(_) => is_slot(self.module, param, ty),
            // The array keeps no claims, so it holds plain addresses.
            Arg::Data(_) => {
                matches!(param, Scalar::Slot(Scalar::Object))
                    && matches!(ty, MirType::Array(item) if **item == MirType::RawPtr)
            }
            Arg::Cell(_) => param == Scalar::Pointer && is_kind(self.module, Scalar::I64, ty),
            Arg::Source(_) => match ty {
                MirType::Stream(_) => param == Scalar::Object,
                MirType::Array(_) => param == Scalar::Buffer,
                _ => false,
            },
            // The function and what it gets first or second: its context or
            // its environment.
            Arg::Body(_) => {
                param == Scalar::Code(1)
                    && params.take()? == Scalar::Pointer
                    && matches!(ty, MirType::Closure { params, .. } if params.is_empty())
            }
            Arg::Callback(_, takes, gives) => {
                self.callback(ty, takes, gives)?;
                // The thunk also takes the outcome and the environment.
                let arity = u8::try_from(takes.len() + 2).ok();
                arity.is_some_and(|arity| param == Scalar::Code(arity))
                    && params.take()? == Scalar::Pointer
            }
            _ => is_kind(self.module, param, ty),
        };
        if fits {
            return Ok(());
        }
        let ty = self.name(ty);
        Err(format!("argument {index} is a {param:?}, not `{ty}`"))
    }

    /// The runtime reads and writes the memory for the arguments and the
    /// result of a closure by the tables in the plan, so the closure has to
    /// have the types of the plan.
    fn callback(&self, ty: &MirType, takes: &[Passed], gives: Passed) -> Check {
        let MirType::Closure { params, ret, .. } = ty else {
            return Err(format!("`{}` is not a closure", self.name(ty)));
        };
        let of = |of: Of| of.ty(|index| self.args.get(index).map(|ty| &**ty), self.dest);
        // Nothing boxes a value again on the way. So what the runtime passes
        // has to fit the parameter, and the result has to fit the table.
        type Fits = fn(&MirType, &MirType) -> bool;
        let is = |passed: Passed, ty: &MirType, fits: Fits| match passed {
            Passed::Value(value) => of(value).is_some_and(|value| fits(value, ty)),
            Passed::Optional(value) => match ty {
                MirType::Enum(id) => {
                    let payload = self.module.optional_payload(*id);
                    of(value)
                        .zip(payload)
                        .is_some_and(|(value, payload)| fits(value, payload))
                }
                _ => false,
            },
            Passed::Word(kind) => is_kind(self.module, kind, ty),
            Passed::Nothing => ty.is_void(),
        };
        if params.len() == takes.len()
            && (takes.iter().zip(params))
                .all(|(passed, ty)| is(*passed, ty, |value, param| compatible_value(param, value)))
            && is(gives, ret, compatible_value)
        {
            return Ok(());
        }
        let ty = self.name(ty);
        Err(format!(
            "the callback `{ty}` does not take {takes:?} and return {gives:?}"
        ))
    }

    /// An argument that codegen adds.
    fn added(&self, arg: Arg, reply: Reply, params: &mut Params) -> Check {
        use Scalar::{Bool, Code, Elems, Entries, I32, I64, Members, Pointer, Slot};
        let param = params.take()?;
        let known = |of: Of| {
            let ty = of.ty(|index| self.args.get(index).map(|ty| &**ty), self.dest);
            ty.is_some()
        };
        let fits = match arg {
            Arg::Elems(of) => param == Elems && known(of),
            Arg::Members(of) => param == Members && known(of),
            Arg::Entries(of) => param == Entries && known(of),
            Arg::Cyclic(of) => param == Bool && known(of),
            Arg::SecondOffset | Arg::ItemOffset => param == I64,
            Arg::Accept => param == Code(2),
            // No key, so no code, no environment and no table for one.
            Arg::Null => matches!(param, Code(_) | Pointer | Members),
            Arg::Found => param == Pointer,
            Arg::Site => param == Pointer && params.take()? == I64,
            Arg::FileLine => param == Pointer && params.take()? == I64 && params.take()? == I32,
            Arg::Message => param == Slot(&Scalar::Buffer),
            // Without a destination nobody reads the slot.
            Arg::Out => self.dest.is_none_or(|dest| {
                let value = self.value(reply, dest);
                value.is_some_and(|value| is_slot(self.module, param, value))
            }),
            _ => false,
        };
        if fits {
            return Ok(());
        }
        Err(match (arg, self.dest) {
            (Arg::Out, Some(dest)) => {
                format!("the result is a {param:?}, not `{}`", self.name(dest))
            }
            _ => format!("codegen adds {arg:?} where the function takes a {param:?}"),
        })
    }

    /// The part of the destination that the runtime writes.
    fn value<'a>(&'a self, reply: Reply, dest: &'a MirType) -> Option<&'a MirType> {
        match (reply, dest) {
            (Reply::Optional | Reply::Next, MirType::Enum(id)) => self.module.optional_payload(*id),
            (Reply::Checked(..), MirType::Enum(id)) => {
                self.module.result_parts(*id).map(|(ok, _)| ok)
            }
            (Reply::Optional | Reply::Next | Reply::Checked(..), _) => None,
            _ => Some(dest),
        }
    }

    fn reply(&self, reply: Reply, result: Option<Scalar>) -> Check {
        let dest = self.dest.filter(|ty| !ty.is_void());
        let fits = match (reply, result) {
            // The exits of the call take a status that nobody stores.
            (Reply::Value, Some(Scalar::I8)) if dest.is_none() && self.leaves => true,
            (Reply::Value, Some(kind)) => match self.dest {
                Some(ty) => is_kind(self.module, kind, ty),
                None => true,
            },
            (Reply::Value, None) => dest.is_none(),
            (Reply::Filled, result) => result.is_none(),
            (Reply::Status, result) => result.is_none_or(|kind| kind == Scalar::I8),
            (Reply::Optional, result) => result == Some(Scalar::Bool) && self.fills(reply),
            (Reply::Next, result) => result == Some(Scalar::I8) && self.fills(reply),
            (Reply::Checked(..), result) => result == Some(Scalar::I32) && self.fills(reply),
            (Reply::Boundary, result) => {
                let parts = |ty: &MirType| match ty {
                    MirType::Enum(id) => self.module.result_parts(*id).is_some(),
                    _ => false,
                };
                result == Some(Scalar::I8) && self.dest.is_some_and(parts)
            }
        };
        if fits {
            return Ok(());
        }
        let returned = result.map_or("nothing".into(), |kind| format!("a {kind:?}"));
        let ty = self.name(self.dest.unwrap_or(&MirType::Void));
        Err(format!("it returns {returned}, not `{ty}`"))
    }

    /// A result that only a slot could carry needs one.
    fn written(&self, plan: &[Arg], reply: Reply) -> Check {
        let slot = plan.iter().any(|arg| matches!(arg, Arg::Out));
        let direct = matches!(reply, Reply::Value | Reply::Boundary);
        let value = self.dest.and_then(|dest| self.value(reply, dest));
        match value {
            Some(value) if !slot && !direct && !value.is_void() => {
                let value = self.name(value);
                Err(format!("nothing carries the result `{value}`"))
            }
            _ => Ok(()),
        }
    }

    /// Whether the destination has a part for what the runtime found.
    fn fills(&self, reply: Reply) -> bool {
        self.dest
            .is_none_or(|dest| self.value(reply, dest).is_some())
    }
}

/// The parameters of the C function that no argument fills yet.
struct Params {
    left: std::slice::Iter<'static, Scalar>,
    /// How many arguments the call has.
    given: usize,
}

impl Params {
    fn take(&mut self) -> Result<Scalar, String> {
        let given = self.given;
        let next = self.left.next().copied();
        next.ok_or_else(|| format!("the function takes fewer arguments, found {given}"))
    }
}
