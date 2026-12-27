//! Finch closures that the runtime calls. The runtime passes arguments and
//! results by address, whatever their type, so most closures need a thunk.

use cranelift_codegen::ir::{InstBuilder, Value, condcodes::IntCC};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::{DataId, FuncId as ClifFuncId};
use finch_abi::status::CHECKED_CALL_OK;
use finch_abi::{
    CallStatus, DestroyFieldsFn, OBJ_HEADER_SIZE, PromoteChildrenFn, RtAcceptThunk, RtBinaryThunk,
    RtBodyThunk, RtNullaryThunk, RtUnaryThunk, TypeDesc, TypeFlags, symbols,
};
use finch_diagnostics::Span;
use finch_mir::MirType;

use super::status::status_word;
use crate::abi::{FuncAbiMode, compute_indirect_sig};
use crate::descriptors::type_desc_bytes;
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::PTR_SIZE;
use crate::lower::ModuleCodegen;
use crate::lower::callback::signature;
use crate::lower::emit::{
    ClifOutput, build_local, call, constant, load_closure, load_ptr, store, zeroed_slot,
};
use crate::lower::func::{FuncLowering, LoweredValue};

/// A function and its environment as the runtime calls them.
pub(super) struct Callback {
    pub(super) function: Value,
    pub(super) environment: Value,
    /// An environment to release after the call that borrows it.
    pub(super) owned: Option<Value>,
}

/// Prepare a closure that a runtime call borrows.
pub(super) fn borrow(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    closure: LoweredValue,
    ty: &MirType,
    span: Span,
) -> Result<Callback, CodegenError> {
    prepare(fl, fb, closure, ty, true, span)
}

/// Prepare a closure whose environment the runtime takes over.
pub(super) fn transfer(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    closure: LoweredValue,
    ty: &MirType,
    span: Span,
) -> Result<Callback, CodegenError> {
    prepare(fl, fb, closure, ty, false, span)
}

/// A closure without parameters needs no thunk. For any other, a counted
/// object holds the function and environment that the thunk calls.
fn prepare(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    closure: LoweredValue,
    ty: &MirType,
    borrowed: bool,
    span: Span,
) -> Result<Callback, CodegenError> {
    let (MirType::Closure { params, ret, .. }, LoweredValue::Addr { addr, .. }) = (ty, closure)
    else {
        return Err(fl.invalid(format!("expected runtime callback, got {ty:?}"), span));
    };
    let (function, environment) = load_closure(fb, addr);
    fl.call_runtime(fb, symbols::RT_MAKE_SHARED, &[environment])?;
    if params.is_empty() {
        let function = owned_entry(fl, fb, function, environment)?;
        return Ok(Callback {
            function,
            environment,
            owned: None,
        });
    }

    let thunk = slot_thunk(fl.cg, params, ret)?;
    let thunk = fl.func_addr(fb, thunk);
    let descriptor = pair_desc(fl.cg)?;
    let descriptor = fl.data_addr(fb, descriptor);
    if borrowed {
        fl.call_runtime(fb, symbols::RT_RC_INC, &[environment])?;
    }
    let pair = fl.runtime_value(fb, symbols::RT_ALLOC_OBJ, &[descriptor])?;
    store(fb, function, pair, OBJ_HEADER_SIZE);
    store(fb, environment, pair, OBJ_HEADER_SIZE + PTR_SIZE);
    fl.call_runtime(fb, symbols::RT_MAKE_SHARED, &[pair])?;
    Ok(Callback {
        function: thunk,
        environment: pair,
        owned: borrowed.then_some(pair),
    })
}

/// The descriptor of the object that holds a function and its environment.
fn pair_desc(cg: &mut ModuleCodegen<'_>) -> Result<DataId, CodegenError> {
    if let Some(id) = cg.callback_desc {
        return Ok(id);
    }
    let mut hooks = Vec::new();
    let conv = default_call_conv(cg.target);
    for (offset, name, sig, operation) in [
        (
            std::mem::offset_of!(TypeDesc, destroy_fields),
            "__finch_callback_destroy",
            signature::<DestroyFieldsFn>(conv),
            symbols::RT_RC_DEC,
        ),
        (
            std::mem::offset_of!(TypeDesc, promote_children),
            "__finch_callback_promote",
            signature::<PromoteChildrenFn>(conv),
            symbols::RT_MAKE_SHARED,
        ),
    ] {
        let operation = cg.ensure_known_runtime_import(operation)?;
        let module = &mut cg.object_module;
        let hook = build_local(
            module,
            name,
            sig,
            &mut ClifOutput::Skip,
            |module, fb, args| {
                let environment = load_ptr(fb, args[0], PTR_SIZE);
                call(module, fb, operation, &[environment]);
                fb.ins().return_(&[]);
                Ok(())
            },
        )?;
        hooks.push((offset, hook));
    }
    let bytes = type_desc_bytes(
        0x4649_4E43_485F_4357, // "FINCH_CW"
        OBJ_HEADER_SIZE + 2 * PTR_SIZE,
        PTR_SIZE,
        OBJ_HEADER_SIZE,
        TypeFlags::SHAREABLE,
    );
    let name = Some("__finch_callback_desc");
    let id = constant(&mut cg.object_module, name, PTR_SIZE, bytes, &hooks, &[])?;
    cg.callback_desc = Some(id);
    Ok(id)
}

/// `(outcome, pair, argument addresses...) -> status` for closures of one
/// type. It takes over the pair and the arguments.
fn slot_thunk(
    cg: &mut ModuleCodegen<'_>,
    params: &[MirType],
    ret: &MirType,
) -> Result<ClifFuncId, CodegenError> {
    let key = (params.to_vec(), ret.clone());
    if let Some(&id) = cg.slot_thunks.get(&key) {
        return Ok(id);
    }
    let release = cg.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;
    let (target, _) = compute_indirect_sig(
        cg.mir,
        params,
        ret,
        true,
        FuncAbiMode::ThreeExit,
        &mut cg.layouts,
        cg.target,
    );
    let conv = default_call_conv(cg.target);
    let sig = match params {
        [] => signature::<RtNullaryThunk>(conv),
        [_] => signature::<RtUnaryThunk>(conv),
        [_, _] => signature::<RtBinaryThunk>(conv),
        _ => {
            let message = "the runtime calls no closure with more than two parameters";
            return Err(CodegenError::Module(message.to_owned()));
        }
    };
    let name = format!(
        "__finch_slot_thunk_{}_{}",
        params.len(),
        cg.slot_thunks.len()
    );
    let (mir, layouts) = (cg.mir, &mut cg.layouts);
    let module = &mut cg.object_module;
    let id = build_local(
        module,
        &name,
        sig,
        &mut ClifOutput::Skip,
        |module, fb, slots| {
            let pair = slots[1];
            let function = load_ptr(fb, pair, OBJ_HEADER_SIZE);
            let environment = load_ptr(fb, pair, OBJ_HEADER_SIZE + PTR_SIZE);
            let mut args = vec![slots[0], environment];
            for (ty, addr) in params.iter().zip(&slots[2..]) {
                let layout = layouts.type_layout(mir, ty);
                args.extend(LoweredValue::at(fb, *addr, &layout).word());
            }
            // The closure borrows its environment and owns its arguments.
            let status = status_of(fb, function, target, &args);
            call(module, fb, release, &[pair]);
            fb.ins().return_(&[status]);
            Ok(())
        },
    )?;
    cg.slot_thunks.insert(key, id);
    Ok(id)
}

/// Call through a pointer and return the status.
fn return_call(
    fb: &mut FunctionBuilder<'_>,
    function: Value,
    sig: cranelift_codegen::ir::Signature,
    args: &[Value],
) {
    let status = status_of(fb, function, sig, args);
    fb.ins().return_(&[status]);
}

fn status_of(
    fb: &mut FunctionBuilder<'_>,
    function: Value,
    sig: cranelift_codegen::ir::Signature,
    args: &[Value],
) -> Value {
    let sig = fb.import_signature(sig);
    let inst = fb.ins().call_indirect(sig, function, args);
    fb.inst_results(inst)[0]
}

/// What the runtime calls for a closure without parameters, if it hands the
/// environment over. The code itself borrows it, so a function in between has
/// to release it. Without captures there is nothing to release.
pub(super) fn owned_entry(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    function: Value,
    environment: Value,
) -> Result<Value, CodegenError> {
    let thunk = environment_thunk(fl.cg)?;
    let thunk = fl.func_addr(fb, thunk);
    let captures = fb.ins().icmp_imm_s(IntCC::NotEqual, environment, 0);
    Ok(fb.ins().select(captures, thunk, function))
}

/// `(outcome, environment) -> status` for any closure without parameters. It
/// takes over the environment, which starts with the address of the code.
fn environment_thunk(cg: &mut ModuleCodegen<'_>) -> Result<ClifFuncId, CodegenError> {
    if let Some(id) = cg.environment_thunk {
        return Ok(id);
    }
    let conv = default_call_conv(cg.target);
    let release = cg.ensure_known_runtime_import(symbols::RT_RC_DEC)?;
    let id = build_local(
        &mut cg.object_module,
        "__finch_environment_thunk",
        signature::<RtNullaryThunk>(conv),
        &mut ClifOutput::Skip,
        |module, fb, args| {
            let function = load_ptr(fb, args[1], OBJ_HEADER_SIZE);
            let sig = signature::<RtNullaryThunk>(conv);
            let status = status_of(fb, function, sig, args);
            call(module, fb, release, &[args[1]]);
            fb.ins().return_(&[status]);
            Ok(())
        },
    )?;
    cg.environment_thunk = Some(id);
    Ok(id)
}

/// `(context) -> status`, where the context holds the function, environment
/// and outcome of a body that takes no arguments. It borrows the environment.
pub(super) fn body(cg: &mut ModuleCodegen<'_>) -> Result<ClifFuncId, CodegenError> {
    if let Some(id) = cg.body_thunk {
        return Ok(id);
    }
    let conv = default_call_conv(cg.target);
    let id = build_local(
        &mut cg.object_module,
        "__finch_body_thunk",
        signature::<RtBodyThunk>(conv),
        &mut ClifOutput::Skip,
        |_, fb, args| {
            let [function, environment, outcome] =
                [0, 1, 2].map(|word| load_ptr(fb, args[0], word * PTR_SIZE));
            let sig = signature::<RtNullaryThunk>(conv);
            return_call(fb, function, sig, &[outcome, environment]);
            Ok(())
        },
    )?;
    cg.body_thunk = Some(id);
    Ok(id)
}

/// `(listener, out) -> status` for the next connection of a listener. The
/// stream ends at an error and has no use for the message.
pub(super) fn accept(cg: &mut ModuleCodegen<'_>) -> Result<ClifFuncId, CodegenError> {
    if let Some(id) = cg.accept_thunk {
        return Ok(id);
    }
    let conv = default_call_conv(cg.target);
    let accept = cg.ensure_known_runtime_import(symbols::RT_FINCH_LISTENER_ACCEPT)?;
    let release = cg.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;
    let id = build_local(
        &mut cg.object_module,
        "__finch_accept_thunk",
        signature::<RtAcceptThunk>(conv),
        &mut ClifOutput::Skip,
        |module, fb, args| {
            let listener = load_ptr(fb, args[0], OBJ_HEADER_SIZE);
            let socket = zeroed_slot(fb, PTR_SIZE);
            let message = zeroed_slot(fb, PTR_SIZE);
            let inst = call(module, fb, accept, &[listener, socket, message]);
            let status = fb.inst_results(inst)[0];
            // Other values are kinds of error.
            let succeeded = i64::from(CHECKED_CALL_OK);
            let succeeded = fb.ins().icmp_imm_s(IntCC::Equal, status, succeeded);
            let (ok, err) = (fb.create_block(), fb.create_block());
            fb.ins().brif(succeeded, ok, &[], err, &[]);

            fb.switch_to_block(ok);
            let socket = load_ptr(fb, socket, 0);
            store(fb, socket, args[1], 0);
            let status = status_word(fb, CallStatus::Ok);
            fb.ins().return_(&[status]);

            fb.switch_to_block(err);
            let message = load_ptr(fb, message, 0);
            call(module, fb, release, &[message]);
            let status = status_word(fb, CallStatus::Err);
            fb.ins().return_(&[status]);
            Ok(())
        },
    )?;
    cg.accept_thunk = Some(id);
    Ok(id)
}
