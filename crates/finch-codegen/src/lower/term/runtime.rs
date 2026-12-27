//! Runtime calls whose C signature needs more than the MIR arguments: values
//! passed by address, tables that describe an element type, callbacks and
//! result slots. [`plan`] states each of them once. Lowering asks
//! `ModuleCodegen` for a table the first time a plan passes one.

use std::mem::offset_of;

use cranelift_codegen::ir::{BlockArg, InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::BufferHeader;
use finch_abi::prelude_cases::PreludeEnum;
use finch_abi::status::{
    CHECKED_CALL_CANCELLED, CHECKED_CALL_OK, CODEC_PARSE_DUPLICATE_KEY, Failure,
};
use finch_abi::symbols::*;
use finch_mir::{
    EnumDef, EnumShape, FuncId, MirConst, MirModule, MirType, OPT_NONE_TAG, OPT_SOME_TAG, Operand,
    RES_ERR_TAG, RES_OK_TAG,
};

use super::status::{dispatch_status, unless_cancelled};
use super::{Call, boundary, callbacks, service, tasks};
use crate::error::CodegenError;
use crate::layout::{PTR_CLIF_TYPE, PTR_SIZE, TypeLayout, align_up};
use crate::lower::ModuleSlot;
use crate::lower::emit::{emit_memcpy, load, load_ptr, store, store_const};
use crate::lower::func::{FuncLowering, LoweredValue};
use crate::lower::rvalue::store_value_at;

/// A type that a call names through its arguments or its result.
#[derive(Clone, Copy)]
pub(crate) enum Of {
    Arg(usize),
    /// What an array, set or stream argument holds.
    Item(usize),
    /// What a callback argument returns.
    Returned(usize),
    Result,
    ResultItem,
}

impl Of {
    fn ty(
        self,
        arg: impl Fn(usize) -> Option<MirType>,
        result: Option<&MirType>,
    ) -> Option<MirType> {
        let item = |ty| match ty {
            MirType::Stream(item) | MirType::Array(item) | MirType::Set(item) => Some(*item),
            _ => None,
        };
        match self {
            Self::Arg(index) => arg(index),
            Self::Item(index) => arg(index).and_then(item),
            Self::Returned(index) => match arg(index)? {
                MirType::Closure { ret, .. } => Some(*ret),
                _ => None,
            },
            Self::Result => result.cloned(),
            Self::ResultItem => result.cloned().and_then(item),
        }
    }
}

/// What the runtime receives in the place of one or two C arguments.
#[derive(Clone, Copy)]
pub(crate) enum Arg {
    /// Every MIR argument, unchanged.
    Words,
    /// One MIR argument, unchanged.
    Word(usize),
    /// The address of a copy of an argument.
    Address(usize),
    /// The elements of an array of handles.
    Data(usize),
    /// The tables for an array element, a set and a dictionary.
    Elems(Of),
    Members(Of),
    Entries(Of),
    /// Whether values of this type can be part of a cycle.
    Cyclic(Of),
    /// A function that takes its arguments by address, and its environment.
    Callback(usize),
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
#[derive(Clone, Copy)]
pub(crate) enum Reply {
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
}

/// How much the runtime writes for `.ok` of a checked call.
#[derive(Clone, Copy)]
pub(crate) enum Width {
    /// One word at most.
    One,
    /// Two words. Only datagrams have them, for their bytes and their senders.
    Two,
}

/// The tags that a failure of the JSON parser or of the check for unknown
/// keys selects. Bad syntax is an invalid value where there is no document.
struct CodecTags {
    syntax: u32,
    unknown_key: u32,
    duplicate_key: u32,
}

impl CodecTags {
    fn of(error: &EnumDef) -> Option<Self> {
        use finch_abi::prelude_cases::{DecodeErrorCase as Decode, JsonErrorCase as Json};
        match error.shape {
            EnumShape::Prelude(PreludeEnum::JsonError) => Some(Self {
                syntax: Json::InvalidSyntax.tag(),
                unknown_key: Json::UnknownKey.tag(),
                duplicate_key: Json::DuplicateKey.tag(),
            }),
            EnumShape::Prelude(PreludeEnum::DecodeError) => Some(Self {
                syntax: Decode::InvalidValue.tag(),
                unknown_key: Decode::UnknownKey.tag(),
                duplicate_key: Decode::DuplicateKey.tag(),
            }),
            _ => None,
        }
    }
}

/// How to make a call with this many MIR arguments, for one that needs it.
fn plan(name: &str, args: usize) -> Option<(&'static [Arg], Reply)> {
    use Arg::*;
    use Of::{Item, ResultItem, Returned};
    use Reply::*;
    let spelled: (&'static [Arg], Reply) = match name {
        // A failed check: its text, then where the check is.
        RT_ASSERT_FAIL | RT_PRECONDITION_FAIL => (&[Words, FileLine], Value),
        RT_TEST_NOTE => (&[Word(0), FileLine], Value),
        // Always answers that the task is cancelled, so the call leaves
        // by its cancellation edge.
        RT_TEST_REQUIRE => (&[Word(0), FileLine], Status),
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
        RT_TASKS_PAR_RACE => (&[Callback(0), Callback(1), Elems(Of::Result), Out], Status),

        RT_STREAM_CURSOR_NEXT => (&[Word(0), Found, Out], Next),
        RT_STREAM_FROM_ARRAY | RT_STREAM_LATEST => (&[Word(0), Elems(Item(0))], Value),
        RT_STREAM_FROM_SET => (&[Word(0), Members(Item(0)), Elems(Item(0))], Value),
        RT_STREAM_FROM_PULL => (
            &[
                Callback(0),
                Callback(1),
                Elems(Returned(0)),
                Elems(Returned(1)),
                Elems(ResultItem),
                ItemOffset,
            ],
            Value,
        ),
        RT_STREAM_MAP => (
            &[Word(0), Callback(1), Elems(Item(0)), Elems(ResultItem)],
            Value,
        ),
        RT_STREAM_FILTER => (&[Word(0), Callback(1), Elems(Item(0))], Value),
        RT_STREAM_CHAIN | RT_STREAM_MERGE_TWO => (&[Word(0), Word(1), Elems(ResultItem)], Value),
        RT_STREAM_MERGE_ARRAY => (&[Word(0), Elems(ResultItem)], Value),
        RT_STREAM_ZIP => (
            &[
                Word(0),
                Word(1),
                Elems(Item(0)),
                Elems(Item(1)),
                Elems(ResultItem),
                SecondOffset,
            ],
            Value,
        ),
        RT_STREAM_BATCHED => (&[Words, Elems(Item(0)), Cyclic(Item(0))], Value),
        RT_STREAM_BUFFER => (&[Words, Elems(Item(0))], Value),
        RT_STREAM_PAR_MAP => (
            &[
                Word(0),
                Word(1),
                Word(2),
                Word(3),
                Callback(4),
                Elems(Item(0)),
                Elems(ResultItem),
            ],
            Value,
        ),
        RT_STREAM_TO_ARRAY => (&[Word(0), Elems(Item(0)), Cyclic(Item(0)), Out], Status),
        RT_STREAM_PAR_EACH | RT_ARRAY_PAR_EACH => {
            (&[Word(0), Word(1), Callback(2), Elems(Item(0))], Status)
        }
        RT_STREAM_PAR_REDUCE | RT_ARRAY_PAR_REDUCE => (
            &[
                Word(0),
                Word(1),
                Callback(2),
                Callback(3),
                Callback(4),
                Elems(Item(0)),
                Elems(Of::Result),
                Out,
            ],
            Status,
        ),
        RT_ARRAY_PAR_MAP => (
            &[
                Word(0),
                Word(1),
                Word(2),
                Callback(3),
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
                Word(0),
                Word(1),
                Word(2),
                Callback(3),
                Members(Returned(3)),
                Callback(4),
                Elems(Item(0)),
                Elems(ResultItem),
            ],
            Value,
        ),
        RT_STREAM_WORKLIST => (
            &[
                Word(0),
                Word(1),
                Word(2),
                Null,
                Null,
                Null,
                Callback(3),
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

/// Lowers a runtime call that has a plan or a shape of its own. For any
/// other, `false` leaves it to the signature that the runtime declares.
pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    call: &Call<'_>,
) -> Result<bool, CodegenError> {
    match name {
        RT_MODULE_ATOMIC | RT_MODULE_SERVICE => module_handle(fl, fb, name, call)?,
        RT_CONSTANT_KEEP => keep_constant(fl, fb, call)?,
        RT_ACTOR_ENTER => {
            let actor = call.word(fl, 0)?;
            let (&[.., site, len], Some(cancel)) =
                (fb.block_params(fl.blocks[0]), call.exits.cancel)
            else {
                let message = "actor acquisition needs a call site and a cancellation edge";
                return Err(fl.invalid(message, call.span));
            };
            let granted = fl.runtime_value(fb, name, &[actor, site, len])?;
            fb.ins().brif(granted, call.exits.ok, &[], cancel, &[]);
        }
        RT_POLL_CHECK => {
            if let (Some(word), None) = (fl.poll_word, call.dest) {
                // Go on if nobody wants anything. The word belongs to the
                // task that runs this call from its start to its end, and
                // `requests.rs` explains why a plain load is enough.
                // Cranelift cannot reuse an older load for this one, because
                // the paths of every check join behind a call.
                let asks = fb.create_block();
                fb.set_cold_block(asks);
                let requests = load(fb, types::I32, word, 0);
                fb.ins().brif(requests, asks, &[], call.exits.ok, &[]);
                fb.switch_to_block(asks);
            }
            return Ok(false);
        }
        RT_STRING_BYTE_AT => {
            let byte = [call.word(fl, 0)?, call.word(fl, 1)?];
            let byte = fl.read_byte(fb, byte)?;
            call.finish(fl, fb, LoweredValue::Scalar(byte))?;
        }
        RT_ARRAY_PUSH => {
            if let MirType::Array(item) = &call.ty
                && let Some((value, _)) = call.args.get(1)
                && let layout = fl.type_layout(item)
                && fl.is_plain(item, &layout, *value)
            {
                let array = call.word(fl, 0)?;
                let runtime = FuncLowering::push_in_place(fb, array, &layout, *value);
                call.finish(fl, fb, LoweredValue::Scalar(array))?;
                fb.switch_to_block(runtime);
            }
            let Some((args, reply)) = plan(name, call.args.len()) else {
                return Ok(false);
            };
            planned(fl, fb, name, args, reply, call)?;
        }
        RT_ARRAY_LEN | RT_DICT_LEN | RT_SET_LEN => length(fl, fb, call)?,
        RT_SCOPE_DRAIN => tasks::drain(fl, fb, call)?,
        RT_UNPACK_PAR_ERR => tasks::take_error(fl, fb, call)?,
        RT_SCOPE_SIGNAL_ERR => tasks::signal_error(fl, fb, call)?,
        RT_SCOPE_SPAWN => tasks::spawn(fl, fb, call)?,
        RT_TEST_AFTERWARDS => tasks::after_test(fl, fb, call)?,
        RT_TASK_JOIN => tasks::join(fl, fb, call)?,
        RT_SCOPE_WITH_TIMEOUT | RT_TASKS_WITH_CANCELLATION_RUN => {
            boundary::lower(fl, fb, name, call)?;
        }
        RT_SERVICE_SERVE | RT_SERVICE_CALL => service::lower(fl, fb, name, call)?,
        _ => match plan(name, call.args.len()) {
            Some((args, reply)) => planned(fl, fb, name, args, reply, call)?,
            None => return Ok(false),
        },
    }
    Ok(true)
}

/// Reads the length from the header of a collection. A null handle is empty.
fn length(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let buffer = call.word(fl, 0)?;
    let (filled, done) = (fb.create_block(), fb.create_block());
    let length = fb.append_block_param(done, types::I64);
    let zero = fb.ins().iconst(types::I64, 0);
    fb.ins()
        .brif(buffer, filled, &[], done, &[BlockArg::Value(zero)]);
    fb.switch_to_block(filled);
    let stored = load(fb, types::I64, buffer, offset_of!(BufferHeader, len));
    fb.ins().jump(done, &[BlockArg::Value(stored)]);
    fb.switch_to_block(done);
    call.finish(fl, fb, LoweredValue::Scalar(length))
}

/// A new constant goes into the slot of the function that made it.
fn keep_constant(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let [Operand::Const(MirConst::Int { value, .. }), _] = call.operands else {
        let message = "a constant needs the function that makes it";
        return Err(fl.invalid(message, call.span));
    };
    let cell = fl
        .cg
        .module_slot(ModuleSlot::Constant(FuncId::new(*value as u32)))?;
    let cell = fl.data_addr(fb, cell);
    let made = call.word(fl, 1)?;
    fl.call_runtime(fb, RT_CONSTANT_KEEP, &[cell, made])?;
    call.finish(fl, fb, LoweredValue::ZeroSized)
}

/// A module-level atomic or service lives in one cell for the whole process.
/// The first use creates the object.
fn module_handle(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let [Operand::Const(MirConst::Int { value, .. }), _] = call.operands else {
        let message = "module handle needs a declaration and initializer";
        return Err(fl.invalid(message, call.span));
    };
    let cell = fl.cg.module_slot(ModuleSlot::State(*value))?;
    let cell = fl.data_addr(fb, cell);
    let initializer = call.word(fl, 1)?;
    let handle = fl.runtime_value(fb, name, &[cell, initializer])?;
    call.finish(fl, fb, LoweredValue::Scalar(handle))
}

fn planned(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    plan: &[Arg],
    reply: Reply,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let span = call.span;
    if name == RT_STREAM_FROM_PULL && !valid_factory(fl.cg.mir, call) {
        let message = "a stream factory must open a cursor and step it to an optional item";
        return Err(fl.invalid(message, span));
    }
    let known = |fl: &FuncLowering<'_, '_, '_>, of: Of| {
        of.ty(
            |index| call.args.get(index).map(|(_, ty)| ty.clone()),
            Some(&call.ty),
        )
        .ok_or_else(|| fl.invalid(format!("{name} has no element type"), span))
    };
    let target = Target::of(fl, reply, call);
    if let (Reply::Checked(_, width), Some(value)) = (reply, &target.0) {
        let fits = match width {
            Width::One => value.size <= PTR_SIZE,
            Width::Two => value.size == 2 * PTR_SIZE,
        };
        if !fits {
            let message = format!("{name} cannot return {} bytes", value.size);
            return Err(fl.invalid(message, span));
        }
    }
    let mut args = Vec::with_capacity(plan.len() + 4);
    let mut owned = Vec::new();
    let (mut out, mut found, mut message) = (None, None, None);
    for arg in plan {
        let value = match *arg {
            Arg::Words => {
                for index in 0..call.args.len() {
                    args.push(call.word(fl, index)?);
                }
                continue;
            }
            Arg::Word(index) => call.word(fl, index)?,
            Arg::Address(index) => {
                let Some((value, ty)) = call.args.get(index) else {
                    return Err(fl.invalid(format!("{name} needs argument {index}"), span));
                };
                spill(fl, fb, *value, ty)
            }
            Arg::Data(index) => {
                let array = call.word(fl, index)?;
                match call.args[index].1 {
                    MirType::Array(_) => fl.runtime_value(fb, RT_ARRAY_DATA_PTR, &[array])?,
                    _ => array,
                }
            }
            Arg::Elems(of) => {
                let ty = known(fl, of)?;
                fl.elem_ops(fb, &ty)?
            }
            Arg::Members(of) => {
                let ty = known(fl, of)?;
                let table = fl.cg.set_ops(&ty)?;
                fl.data_addr(fb, table)
            }
            Arg::Entries(of) => {
                let MirType::Dict(key, value) = known(fl, of)? else {
                    return Err(fl.invalid(format!("{name} needs a dictionary"), span));
                };
                let table = fl.cg.dict_ops(&key, &value)?;
                fl.data_addr(fb, table)
            }
            Arg::Cyclic(of) => {
                let cyclic = known(fl, of)?.reaches_cycle(fl.cg.mir);
                fb.ins().iconst(types::I8, i64::from(cyclic))
            }
            Arg::Callback(index) => {
                let Some((value, ty)) = call.args.get(index) else {
                    return Err(fl.invalid(format!("{name} needs callback {index}"), span));
                };
                let callback = callbacks::borrow(fl, fb, *value, ty, span)?;
                args.push(callback.function);
                owned.extend(callback.owned);
                callback.environment
            }
            Arg::Accept => {
                let thunk = callbacks::accept(fl.cg)?;
                fl.func_addr(fb, thunk)
            }
            Arg::SecondOffset => {
                let [first, second] = [Of::Item(0), Of::Item(1)].map(|of| known(fl, of));
                let (first, second) = (fl.type_layout(&first?), fl.type_layout(&second?));
                let offset = align_up(first.size, second.align.max(1));
                fb.ins().iconst(types::I64, offset as i64)
            }
            Arg::ItemOffset => {
                let MirType::Enum(id) = known(fl, Of::Returned(1))? else {
                    return Err(fl.invalid("step callback must return an optional", span));
                };
                let offset = fl.cg.layouts.enum_layout(fl.cg.mir, id).payload_offset;
                fb.ins().iconst(PTR_CLIF_TYPE, offset as i64)
            }
            Arg::Site => {
                args.extend(fl.cg.call_site(fb, span)?);
                continue;
            }
            Arg::FileLine => {
                args.extend(fl.cg.file_line(fb, span)?);
                continue;
            }
            Arg::Null => fb.ins().iconst(PTR_CLIF_TYPE, 0),
            Arg::Out => *out.insert(target.slot(fl, fb)),
            Arg::Found => *found.insert(fl.runtime_found_slot(fb)),
            Arg::Message => *message.insert(fl.runtime_message_slot(fb)),
        };
        args.push(value);
    }
    let inst = fl.call_runtime(fb, name, &args)?;
    let returned = fb.inst_results(inst).first().copied();
    for environment in owned {
        fl.call_runtime(fb, RT_RC_DEC_ACYCLIC, &[environment])?;
    }
    match (reply, returned, out) {
        (Reply::Value, Some(value), _) => call.finish(fl, fb, LoweredValue::Scalar(value)),
        (Reply::Value, None, _) => call.finish(fl, fb, LoweredValue::ZeroSized),
        (Reply::Filled, _, Some(out)) => call.finish_from(fl, fb, out),
        (Reply::Status, Some(status), Some(out)) => {
            unless_cancelled(fl, fb, status, call.exits.cancel)?;
            call.finish_from(fl, fb, out)
        }
        (Reply::Status, Some(status), None) => dispatch_status(fl, fb, status, call.exits),
        // Releasing several locks cannot fail.
        (Reply::Status, None, None) => call.finish(fl, fb, LoweredValue::ZeroSized),
        (Reply::Optional, Some(found), Some(out)) => {
            write_optional(fl, fb, call, &target, found, out)
        }
        (Reply::Next, Some(status), Some(out)) => {
            unless_cancelled(fl, fb, status, call.exits.cancel)?;
            let found = found.map(|found| load(fb, types::I8, found, 0));
            let found = found.unwrap_or(status);
            write_optional(fl, fb, call, &target, found, out)
        }
        (Reply::Checked(failure, _), Some(status), _) => {
            write_checked(fl, fb, call, failure, status, out, message)
        }
        _ => Err(fl.invalid(format!("{name} has no result to read"), span)),
    }
}

/// The factory's cursor goes back into the step function, whose optional
/// result holds an item of the stream.
fn valid_factory(module: &MirModule, call: &Call<'_>) -> bool {
    let (
        [
            (
                _,
                MirType::Closure {
                    params: open,
                    ret: cursor,
                    ..
                },
            ),
            (
                _,
                MirType::Closure {
                    params: step,
                    ret: item,
                    ..
                },
            ),
        ],
        MirType::Stream(expected),
    ) = (call.args, &call.ty)
    else {
        return false;
    };
    let MirType::Enum(id) = **item else {
        return false;
    };
    open.len() == 1
        && step.as_slice() == std::slice::from_ref(&**cursor)
        && module.optional_payload(id) == Some(&**expected)
}

/// The value that the runtime writes: the result itself or what `.some` or
/// `.ok` holds.
struct Target(Option<TypeLayout>);

impl Target {
    fn of(fl: &mut FuncLowering<'_, '_, '_>, reply: Reply, call: &Call<'_>) -> Self {
        let (layouts, mir) = (&mut fl.cg.layouts, fl.cg.mir);
        let field = match reply {
            Reply::Optional | Reply::Next => layouts.optional_layout(mir, &call.ty).map(|o| o.some),
            Reply::Checked(..) => layouts.result_layout(mir, &call.ty).map(|r| r.ok),
            Reply::Value | Reply::Filled | Reply::Status => {
                return Self(Some(call.layout.clone()));
            }
        };
        Self(field.map(|field| fl.type_layout(&field.ty)))
    }

    /// Memory for the value. The first word is zero, because the runtime
    /// writes nothing when there is no value.
    fn slot(&self, fl: &mut FuncLowering<'_, '_, '_>, fb: &mut FunctionBuilder<'_>) -> Value {
        let slot = match &self.0 {
            Some(layout) => fl.runtime_out_slot(
                fb,
                layout.size.max(PTR_SIZE),
                layout.align.max(crate::layout::PTR_ALIGN),
            ),
            None => fl.runtime_out_slot(fb, PTR_SIZE, PTR_SIZE),
        };
        store_const(fb, types::I64, 0, slot, 0);
        slot
    }
}

/// Copy an argument to memory of its own.
pub(super) fn spill(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    value: LoweredValue,
    ty: &MirType,
) -> Value {
    let layout = fl.type_layout(ty);
    if matches!(value, LoweredValue::ZeroSized) {
        return fb.ins().iconst(PTR_CLIF_TYPE, layout.align.max(1) as i64);
    }
    let slot = fl.next_call_arg_slot(
        fb,
        layout.size.max(PTR_SIZE),
        layout.align.max(crate::layout::PTR_ALIGN),
    );
    store_value_at(fb, slot, value, layout.size, layout.align);
    slot
}

/// Finish with `.some` of the value at `payload` if `found` is 1, or `nil`.
fn write_optional(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
    target: &Target,
    found: Value,
    payload: Value,
) -> Result<(), CodegenError> {
    let optional = fl.cg.layouts.optional_layout(fl.cg.mir, &call.ty);
    let (Some(optional), Some(value)) = (optional, &target.0) else {
        let message = format!("expected an optional destination, got {:?}", call.ty);
        return Err(fl.invalid(message, call.span));
    };
    let result = fl.call_result_word_slot(fb, &call.layout);
    // What the runtime found is the tag: 0 for `nil` and 1 for `.some`.
    const _: () = assert!(OPT_NONE_TAG == 0 && OPT_SOME_TAG == 1);
    let tag = fb.ins().uextend(types::I32, found);
    store(fb, tag, result, optional.tag_offset);
    let item = fb.ins().iadd_imm_s(result, optional.some.offset as i64);
    emit_memcpy(fb, item, payload, value.size, value.align);
    call.finish_from(fl, fb, result)
}

/// Finish with a `Result`. Its error is an enum with a message in each case.
fn write_checked(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
    failure: Failure,
    status: Value,
    out: Option<Value>,
    message: Option<Value>,
) -> Result<(), CodegenError> {
    if matches!(failure, Failure::Io)
        && let Some(cancel) = call.exits.cancel
    {
        let cancelled = i64::from(CHECKED_CALL_CANCELLED);
        let cancelled = fb.ins().icmp_imm_s(IntCC::Equal, status, cancelled);
        let ready = fb.create_block();
        fb.ins().brif(cancelled, cancel, &[], ready, &[]);
        fb.switch_to_block(ready);
    }
    let MirType::Enum(id) = call.ty else {
        return call.finish(fl, fb, LoweredValue::ZeroSized);
    };
    let Some(parts) = fl.cg.layouts.result_layout(fl.cg.mir, &call.ty) else {
        let message = format!("expected a Result destination, got {:?}", call.ty);
        return Err(fl.invalid(message, call.span));
    };
    let layout = fl.cg.layouts.enum_layout(fl.cg.mir, id).clone();
    let result = fl.call_result_zeroed_slot(fb, call.layout.size);
    let payload = fb.ins().iadd_imm_s(result, layout.payload_offset as i64);

    let [ok, err, write] = [(); 3].map(|()| fb.create_block());
    let succeeded = i64::from(CHECKED_CALL_OK);
    let succeeded = fb.ins().icmp_imm_s(IntCC::Equal, status, succeeded);
    fb.ins().brif(succeeded, ok, &[], err, &[]);

    fb.switch_to_block(ok);
    // The zeroed slot already holds the tag of `.ok`.
    const _: () = assert!(RES_OK_TAG == 0);
    if let Some(out) = out {
        emit_memcpy(fb, payload, out, parts.ok.size, parts.ok.align);
    }
    fb.ins().jump(write, &[]);

    fb.switch_to_block(err);
    store_const(
        fb,
        types::I32,
        i64::from(RES_ERR_TAG),
        result,
        layout.tag_offset,
    );
    if let (Some(message), MirType::Enum(error)) = (message, &parts.err.ty) {
        // Guessing a tag for another enum could write the wrong case.
        let tags = |fl: &FuncLowering<'_, '_, '_>| {
            let tags = fl.cg.mir.enum_def(*error).and_then(CodecTags::of);
            tags.ok_or_else(|| {
                let message = format!("expected a JsonError or a DecodeError, got {error:?}");
                fl.invalid(message, call.span)
            })
        };
        let tag = match failure {
            Failure::Io | Failure::Tag => status,
            Failure::UnknownKey => {
                let tag = tags(fl)?.unknown_key;
                fb.ins().iconst(types::I32, i64::from(tag))
            }
            Failure::Syntax => {
                let tags = tags(fl)?;
                let duplicated = i64::from(CODEC_PARSE_DUPLICATE_KEY);
                let is_duplicate = fb.ins().icmp_imm_s(IntCC::Equal, status, duplicated);
                let syntax = fb.ins().iconst(types::I32, i64::from(tags.syntax));
                let duplicate = fb.ins().iconst(types::I32, i64::from(tags.duplicate_key));
                fb.ins().select(is_duplicate, duplicate, syntax)
            }
        };
        let error = fl.cg.layouts.enum_layout(fl.cg.mir, *error);
        store(fb, tag, payload, error.tag_offset);
        let message = load_ptr(fb, message, 0);
        store(fb, message, payload, error.payload_offset);
    }
    fb.ins().jump(write, &[]);

    fb.switch_to_block(write);
    call.finish_from(fl, fb, result)
}

#[cfg(test)]
mod tests {
    use finch_abi::ALL_RUNTIME_SYMBOLS;
    use finch_abi::builtins::Scalar;

    use super::*;

    /// Functions that return an `I32` and end in a pointer for another
    /// reason: the code of a foreign call or of a submission, and an order.
    const OTHER_CODES: [&str; 5] = [
        RT_FFI_CALL,
        RT_FFI_CALL_ASYNC,
        RT_FFI_CALL_JOINED,
        RT_RUST_SUBMIT,
        RT_STRING_CMP,
    ];

    /// A row that says how its call fails gets a checked plan: the words,
    /// then where the result goes if the row has a second pointer for it,
    /// then where the message goes. No other row gets one, and one that
    /// returns an `I32` and ends in a pointer is known to mean something else.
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
                        .all(|kind| *kind == Scalar::Pointer)
            };
            let name = row.name;
            let Some(failure) = row.fails else {
                for words in 0..=params.len() {
                    assert!(
                        !matches!(plan(name, words), Some((_, Reply::Checked(..)))),
                        "{name} has a checked plan and no way to fail"
                    );
                }
                assert!(
                    results != [Scalar::I32] || !ends_in(1) || OTHER_CODES.contains(&name),
                    "{name} looks like a checked call and does not say how it fails"
                );
                continue;
            };
            assert_eq!(results, [Scalar::I32], "{name}");
            assert!(ends_in(1), "{name} needs a pointer for the message");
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
        assert_eq!(checked, 57, "checked calls in the symbol table");
    }
}
