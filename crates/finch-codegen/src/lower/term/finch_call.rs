//! The call of a Finch function: directly, through a witness table, a
//! closure or a function pointer, with the result buffer or outcome that
//! its convention asks for.

use cranelift_codegen::ir::{FuncRef, InstBuilder, SigRef, Signature, Value, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::OUTCOME_HEADER_SIZE;
use finch_mir::{MirCallee, MirType};

use super::status::dispatch_outcome;
use super::{Call, externs, runtime};
use crate::abi::{
    FuncAbi, FuncAbiMode, OUTCOME_ALIGN, call_mode, compute_indirect_sig, init_outcome,
    outcome_layout,
};
use crate::descriptors::{WITNESS_METHOD_COUNT_OFFSET, WITNESS_METHODS_OFFSET};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{PTR_SIZE, TypeLayout};
use crate::lower::emit::{emit_memcpy, load_closure, load_ptr, signature};
use crate::lower::func::{FuncLowering, LoweredValue};

/// The code of a Finch function.
enum Code {
    Known(FuncRef),
    Pointer(Value, SigRef),
}

/// How to call a Finch function.
struct Convention {
    mode: FuncAbiMode,
    has_sret: bool,
    /// The type it returns. MIR may discard the result.
    layout: TypeLayout,
    err_size: usize,
    outcome: (usize, usize),
}

impl Convention {
    fn of(abi: &FuncAbi, layout: TypeLayout) -> Self {
        Self {
            mode: abi.mode,
            has_sret: abi.has_sret,
            layout,
            err_size: abi.err_size,
            outcome: (abi.outcome_payload_size, abi.outcome_total_size),
        }
    }
}

pub(super) fn lower_call(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    callee: &MirCallee,
    call: Call<'_>,
) -> Result<(), CodegenError> {
    fl.reset_call_scratch();
    let span = call.span;
    let conv = default_call_conv(fl.cg.target);
    match callee {
        MirCallee::Direct(id) => {
            let Some(&entry) = fl.cg.func_ids.get(id) else {
                return Err(fl.invalid(format!("direct call to unknown function {id}"), span));
            };
            let method = &fl.cg.mir.functions[id.index()];
            let layout = fl.type_layout(&method.return_ty);
            let convention = Convention::of(&fl.cg.func_abis[id], layout);
            // An actor method also learns where the call is, for the
            // description of a wait cycle.
            let body = fl.cg.actor_bodies.get(id).copied();
            let site = match body {
                Some(_) => fl.cg.actor_site(fb, &method.symbol, span)?.to_vec(),
                None => Vec::new(),
            };
            let code = Code::Known(fl.func_ref(fb, body.unwrap_or(entry)));
            call_finch(fl, fb, code, &convention, (None, &site), &call)
        }

        // Load the runtime witness table from the second word of the
        // existential. The slots after the methods hold thunks that take the
        // payload object and always have three exits.
        MirCallee::DynamicWitness { slot, .. } => {
            let Some((LoweredValue::Addr { addr, .. }, MirType::Existential { .. })) =
                call.args.first()
            else {
                return Err(fl.invalid("dynamic witness requires an existential receiver", span));
            };
            let object = load_ptr(fb, *addr, 0);
            let table = load_ptr(fb, *addr, PTR_SIZE);
            let count = load_ptr(fb, table, WITNESS_METHOD_COUNT_OFFSET as usize);
            let methods = load_ptr(fb, table, WITNESS_METHODS_OFFSET as usize);
            let index = fb.ins().iadd_imm_s(count, *slot as i64);
            let offset = fb.ins().ishl_imm_u(index, 3);
            let addr = fb.ins().iadd(methods, offset);
            let thunk = load_ptr(fb, addr, 0);

            let mut params = vec![crate::layout::PTR_CLIF_TYPE; 2];
            for (_, ty) in &call.args[1..] {
                params.extend(fl.type_layout(ty).parameter());
            }
            let sig = fb.import_signature(signature(conv, &params, &[types::I8]));
            let err_size = fl.abi.err_size;
            let convention = Convention {
                mode: FuncAbiMode::ThreeExit,
                has_sret: false,
                outcome: outcome_layout(call.layout.size.max(8), err_size),
                layout: call.layout.clone(),
                err_size,
            };
            let call = Call {
                args: &call.args[1..],
                ..call
            };
            let code = Code::Pointer(thunk, sig);
            call_finch(fl, fb, code, &convention, (Some(object), &[]), &call)
        }

        MirCallee::Witness { table, slot } => {
            let definition = fl.cg.mir.witness_table(*table);
            let Some(&method) = definition.and_then(|table| table.methods.get(*slot)) else {
                let message = format!("witness table {table} slot {slot} out of bounds");
                return Err(fl.invalid(message, span));
            };
            let abi = fl.cg.func_abis[&method].clone();
            let layout = fl.type_layout(&fl.cg.mir.functions[method.index()].return_ty);
            let table = fl.cg.descriptors.witness_tables[table];
            let table = fl.data_addr(fb, table);
            let methods = load_ptr(fb, table, WITNESS_METHODS_OFFSET as usize);
            let function = load_ptr(fb, methods, *slot * PTR_SIZE);
            let convention = Convention::of(&abi, layout);
            let code = Code::Pointer(function, fb.import_signature(abi.signature));
            call_finch(fl, fb, code, &convention, (None, &[]), &call)
        }

        MirCallee::Closure(place) => {
            let (value, ty) = fl.read_place(fb, place, span)?;
            let (LoweredValue::Addr { addr, .. }, MirType::Closure { params, ret, .. }) =
                (value, &ty)
            else {
                return Err(fl.invalid(format!("closure call through type {ty:?}"), span));
            };
            let (function, environment) = load_closure(fb, addr);
            // The closure lends its environment to the call and keeps its
            // own claim, so that it can be called again.
            let (sig, convention) = indirect(fl, params, ret, true, FuncAbiMode::ThreeExit, 0);
            let code = Code::Pointer(function, fb.import_signature(sig));
            call_finch(fl, fb, code, &convention, (Some(environment), &[]), &call)
        }

        MirCallee::FnPtr(place) => {
            let (value, ty) = fl.read_place(fb, place, span)?;
            let function = fl.expect_scalar(value, "FnPtr callee", span)?;
            let MirType::FnPtr { params, ret } = &ty else {
                return Err(fl.invalid(format!("function pointer call through {ty:?}"), span));
            };
            let mode = call_mode(call.exits.cancel.is_some(), call.exits.err.is_some());
            let (sig, convention) = indirect(fl, params, ret, false, mode, fl.abi.err_size);
            let code = Code::Pointer(function, fb.import_signature(sig));
            call_finch(fl, fb, code, &convention, (None, &[]), &call)
        }

        MirCallee::Builtin(id) => {
            crate::lower::builtins::lower(
                fl,
                fb,
                id.declaration(),
                call.args,
                call.dest,
                &call.ty,
                call.exits.cancel,
                span,
            )?;
            fb.ins().jump(call.exits.ok, &[]);
            Ok(())
        }

        MirCallee::Runtime(name) => {
            if runtime::lower(fl, fb, name, &call)? {
                return Ok(());
            }
            externs::lower(fl, fb, name, &call, true)
        }
        MirCallee::Foreign(name) => externs::lower(fl, fb, name, &call, false),
    }
}

fn indirect(
    fl: &mut FuncLowering<'_, '_, '_>,
    params: &[MirType],
    ret: &MirType,
    environment: bool,
    mode: FuncAbiMode,
    err_size: usize,
) -> (Signature, Convention) {
    let layout = fl.type_layout(ret);
    let cg = &mut *fl.cg;
    let (sig, has_sret) = compute_indirect_sig(
        cg.mir,
        params,
        ret,
        environment,
        mode,
        &mut cg.layouts,
        cg.target,
    );
    let convention = Convention {
        mode,
        has_sret,
        outcome: outcome_layout(layout.size, err_size),
        layout,
        err_size,
    };
    (sig, convention)
}

/// Call a Finch function. The result buffer or outcome comes first, then
/// the receiver of a thunk or closure, the arguments and any call site.
fn call_finch(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    code: Code,
    convention: &Convention,
    (receiver, site): (Option<Value>, &[Value]),
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let mut args = Vec::with_capacity(call.args.len() + 4);
    let buffer = match convention.mode {
        FuncAbiMode::Direct if convention.has_sret => {
            Some(fl.call_result_word_slot(fb, &convention.layout))
        }
        FuncAbiMode::Direct => None,
        FuncAbiMode::ThreeExit => Some(stack_outcome(fl, fb, convention.outcome)),
    };
    args.extend(buffer);
    args.extend(receiver);
    push_marshaled_args(fl, fb, call.args, &mut args);
    args.extend(site);
    let inst = match code {
        Code::Known(function) => fb.ins().call(function, &args),
        Code::Pointer(function, sig) => fb.ins().call_indirect(sig, function, &args),
    };
    let result = fb.inst_results(inst).first().copied();
    // The callee's type says what the call wrote, not the destination's.
    let call = &Call {
        layout: convention.layout.clone(),
        ty: MirType::Void,
        ..*call
    };
    match (convention.mode, buffer, result) {
        (FuncAbiMode::ThreeExit, Some(outcome), Some(status)) => {
            dispatch_outcome(fl, fb, status, outcome, convention.err_size, call)
        }
        (_, Some(result), _) => call.finish_from(fl, fb, result),
        (_, None, Some(result)) => call.finish(fl, fb, LoweredValue::Scalar(result)),
        (_, None, None) => call.finish(fl, fb, LoweredValue::ZeroSized),
    }
}

pub(super) fn push_marshaled_args(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    args: &[(LoweredValue, MirType)],
    out: &mut Vec<Value>,
) {
    for (value, ty) in args {
        if let LoweredValue::Addr { addr, .. } = value {
            // The callee reads a copy that later writes cannot change.
            let layout = fl.type_layout(ty);
            let copy = fl.next_call_arg_slot(fb, layout.size, layout.align);
            emit_memcpy(fb, copy, *addr, layout.size, layout.align);
            out.push(copy);
        } else {
            out.extend(value.word());
        }
    }
}

pub(super) fn stack_outcome(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    (payload, total): (usize, usize),
) -> Value {
    let addr = fl.call_result_slot(fb, total.max(OUTCOME_HEADER_SIZE), OUTCOME_ALIGN);
    init_outcome(fb, addr, payload);
    addr
}
