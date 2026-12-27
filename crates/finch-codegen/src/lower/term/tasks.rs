//! Child tasks: `par let`, `scope.spawn` and the failures they leave.

use std::mem::offset_of;

use cranelift_codegen::ir::{BlockArg, InstBuilder, Value, condcodes::IntCC, types};
use cranelift_frontend::{FunctionBuilder, Switch};
use cranelift_module::{FuncId as ClifFuncId, Module};
use finch_abi::child::{Abandon, ChildCall, ChildEntry, Discard};
use finch_abi::tbb::SiblingAdmission;
use finch_abi::{
    CallStatus, OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET, OUTCOME_STATUS_OFFSET, symbols,
};
use finch_mir::{FuncId, MirConst, MirType, Operand};

use super::runtime::spill;
use super::status::{branch_on, dispatch_status, status_word, stop_at_held_cancel};
use super::{Call, TRAP_INVALID_CALL_STATUS, callbacks, payload_addr};
use crate::abi::{FuncAbiMode, outcome_layout};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{PTR_CLIF_TYPE, PTR_SIZE, TypeLayout, align_up};
use crate::lower::ModuleCodegen;
use crate::lower::callback::signature;
use crate::lower::emit::{
    ClifOutput, RELEASE, build, build_local, call, load, load_closure, load_ptr, store, store_const,
};
use crate::lower::func::{FuncLowering, LoweredValue};
use crate::lower::rvalue::store_value_at;
use crate::lower::walk::emit_walk_arc_value;

/// The functions and layout that one kind of `par let` child needs.
#[derive(Debug, Clone)]
pub struct ParThunkEntry {
    /// What a worker calls, and what frees a child that never runs and the
    /// outcome of one that has.
    entry: ClifFuncId,
    abandon: ClifFuncId,
    discard: ClifFuncId,
    /// The context holds the outcome, the pool slot and each capture.
    context_size: usize,
    captures: Vec<(usize, TypeLayout)>,
    outcome_size: usize,
}

/// The size before the payload of an error that crosses a scope, which
/// tells its reader how much to free.
const ERROR_HEADER: usize = 8;

/// Send control to a block for each way a child can end.
fn switch_status(
    fb: &mut FunctionBuilder<'_>,
    status: Value,
    blocks: [cranelift_codegen::ir::Block; 3],
    otherwise: cranelift_codegen::ir::Block,
) {
    let mut switch = Switch::new();
    let statuses = [CallStatus::Ok, CallStatus::Err, CallStatus::Cancel];
    for (status, block) in statuses.into_iter().zip(blocks) {
        switch.set_entry(u128::from(status.as_u8()), block);
    }
    switch.emit(fb, status, otherwise);
}

/// Wait for the children of a scope. The destination, if any, receives the
/// first failure or null.
pub(super) fn drain(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let scope = call.word(fl, 0)?;
    // Run children that no worker has started, one after another,
    // then wait for the rest.
    let [next, run, wait] = [(); 3].map(|()| fb.create_block());
    fb.ins().jump(next, &[]);
    fb.switch_to_block(next);
    let claim = fl.runtime_value(fb, symbols::RT_SCOPE_CLAIM_NEXT, &[scope])?;
    fb.ins().brif(claim, run, &[], wait, &[]);
    fb.switch_to_block(run);
    call_claimed_child(fl, fb, claim)?;
    fb.ins().jump(next, &[]);
    fb.switch_to_block(wait);

    let failure = fl.task_word_slot(fb);
    let null = fb.ins().iconst(PTR_CLIF_TYPE, 0);
    // No consumer means the scope retains ownership of the
    // failure and invokes its type-specific destructor on drain.
    let wanted = call.dest.is_some() && call.exits.err.is_none() && !call.layout.is_zero_sized();
    let output = if wanted { failure } else { null };
    let status = fl.runtime_value(fb, symbols::RT_SCOPE_DRAIN, &[scope, output])?;

    let [ok, err, cancel] = [(); 3].map(|()| fb.create_block());
    switch_status(fb, status, [ok, err, cancel], ok);
    fb.switch_to_block(ok);
    call.finish(fl, fb, LoweredValue::Scalar(null))?;
    fb.switch_to_block(err);
    match call.exits.err {
        Some(err) => {
            fb.ins().jump(err, &[]);
        }
        None => {
            let failure = load_ptr(fb, failure, 0);
            call.finish(fl, fb, LoweredValue::Scalar(failure))?;
        }
    }
    fb.switch_to_block(cancel);
    match call.exits.cancel {
        Some(cancel) => {
            fb.ins().jump(cancel, &[]);
        }
        None => call.finish(fl, fb, LoweredValue::Scalar(null))?,
    }
    Ok(())
}

/// Move a failure out of its box.
pub(super) fn take_error(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let boxed = call.word(fl, 0)?;
    if let Some(dest) = call.dest {
        let payload = fb.ins().iadd_imm_s(boxed, ERROR_HEADER as i64);
        let value = LoweredValue::at(fb, payload, &call.layout);
        fl.write_place(fb, dest, value, call.span)?;
    }
    let size = load(fb, types::I64, boxed, 0);
    fl.call_runtime(fb, symbols::RT_FREE_RAW, &[boxed, size])?;
    fb.ins().jump(call.exits.ok, &[]);
    Ok(())
}

/// Box a failure and hand it to the scope.
pub(super) fn signal_error(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let scope = call.word(fl, 0)?;
    let Some((error, ty)) = call.args.get(1) else {
        return Err(fl.invalid("a scope needs the error it receives", call.span));
    };
    let layout = fl.type_layout(ty);
    let bytes = align_up(ERROR_HEADER + layout.size, 16);
    let size = fb.ins().iconst(types::I64, bytes as i64);
    let boxed = fl.runtime_value(fb, symbols::RT_ALLOC_RAW, &[size])?;
    store(fb, size, boxed, 0);
    if !layout.is_zero_sized() {
        let payload = fb.ins().iadd_imm_s(boxed, ERROR_HEADER as i64);
        store_value_at(fb, payload, *error, layout.size, layout.align);
        // An error is owned by the child until completion. Its
        // parent takes any private state after the child drains.
        let publish = if ty.is_send(fl.cg.mir) {
            symbols::RT_MAKE_SHARED
        } else {
            symbols::RT_MAKE_SHARED_LEAVES
        };
        fl.for_each_reference(fb, payload, ty, [publish; 2])?;
    }
    let cleanup = error_cleanup(fl.cg, bytes, ty)?;
    let cleanup = fl.func_addr(fb, cleanup);
    let args = [scope, boxed, cleanup];
    fl.call_runtime(fb, symbols::RT_SCOPE_SIGNAL_OWNED_ERR, &args)?;
    fb.ins().jump(call.exits.ok, &[]);
    Ok(())
}

pub(super) fn spawn(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let scope = call.word(fl, 0)?;
    if let Some(Operand::Const(MirConst::FnPtr(thunk))) = call.operands.get(1) {
        return spawn_par(fl, fb, *thunk, scope, call);
    }
    let [function, environment] = owned_closure(fl, fb, call)?;
    let args = [scope, function, environment];
    let status = fl.runtime_value(fb, symbols::RT_SCOPE_SPAWN_CLOSURE_VOID, &args)?;
    dispatch_status(fl, fb, status, call.exits)
}

/// `testing.afterwards`. The running case takes the closure over.
pub(super) fn after_test(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let closure = owned_closure(fl, fb, call)?;
    fl.call_runtime(fb, symbols::RT_TEST_AFTERWARDS_CLOSURE, &closure)?;
    fb.ins().jump(call.exits.ok, &[]);
    Ok(())
}

/// The entry and the captures of the closure in argument 1. MIR has already
/// promoted the captures, and the runtime takes them over.
fn owned_closure(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<[Value; 2], CodegenError> {
    let [
        _,
        (LoweredValue::Addr { addr, .. }, MirType::Closure { .. }),
    ] = call.args
    else {
        return Err(fl.invalid("a child task needs a scope and a closure", call.span));
    };
    let (function, environment) = load_closure(fb, *addr);
    let function = callbacks::owned_entry(fl, fb, function, environment)?;
    Ok([function, environment])
}

/// `par let x = f(args...)` as `(scope, thunk, args...)`.
fn spawn_par(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    thunk: FuncId,
    scope: Value,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let child = par_thunk(fl.cg, thunk)?;
    let args = &call.args[2..];
    if args.len() != child.captures.len() {
        let message = "par let capture count disagrees with the child layout";
        return Err(fl.invalid(message, call.span));
    }
    let size = fb.ins().iconst(types::I64, child.outcome_size as i64);
    let outcome = fl.runtime_value(fb, symbols::RT_ALLOC_RAW, &[size])?;
    // Match the ABI's u32 payload byte count without clobbering
    // the adjacent scope ID. Join adds the header back when freeing.
    let payload = (child.outcome_size - OUTCOME_HEADER_SIZE) as i64;
    store_const(
        fb,
        types::I32,
        payload,
        outcome,
        OUTCOME_PAYLOAD_SIZE_OFFSET,
    );

    // Waiting for a pool slot may park. Ordinary captures are already
    // local snapshots. Copy projected memory now so both branches see
    // the value that was evaluated before the wait.
    let mut captures = Vec::with_capacity(args.len());
    for (operand, (value, ty)) in call.operands[2..].iter().zip(args) {
        captures.push(match value {
            LoweredValue::Addr { size, align, .. }
                if operand.place().is_some_and(|place| !place.is_local()) =>
            {
                LoweredValue::Addr {
                    addr: spill(fl, fb, *value, ty),
                    size: *size,
                    align: *align,
                }
            }
            _ => *value,
        });
    }
    let discard = fl.func_addr(fb, child.discard);
    let definition = &fl.cg.mir.functions[thunk.index()];
    let propagates = i64::from(definition.error_ty.is_some());
    let propagates = fb.ins().iconst(types::I8, propagates);

    // A child runs inline if its parent already owns a pool slot, or
    // if the parent would only wait for it. An interrupted
    // waiter must discard its captures without starting a child.
    let token = fl.task_word_slot(fb);
    let null = fb.ins().iconst(PTR_CLIF_TYPE, 0);
    let parent_waits = i64::from(definition.parent_waits);
    let parent_waits = fb.ins().iconst(types::I8, parent_waits);
    let decision = fl.runtime_value(fb, symbols::RT_POOL_ADMIT_SIBLING, &[token, parent_waits])?;
    let [pack, abandon, spawn, inline, done] = [(); 5].map(|()| fb.create_block());
    let task = fb.append_block_param(done, PTR_CLIF_TYPE);
    let runs_here = SiblingAdmission::Inline as i64;
    let runs_here = fb.ins().icmp_imm_s(IntCC::Equal, decision, runs_here);
    fb.ins().brif(runs_here, inline, &[], pack, &[]);

    fb.switch_to_block(pack);
    // Use the same typed destructor for cancellation on either
    // side of the handoff. The success payload is still uninitialized.
    let size = fb.ins().iconst(types::I64, child.context_size as i64);
    let context = fl.runtime_value(fb, symbols::RT_ALLOC_RAW, &[size])?;
    store(fb, outcome, context, 0);
    for ((offset, layout), capture) in child.captures.iter().zip(&captures) {
        let addr = fb.ins().iadd_imm_s(context, *offset as i64);
        store_value_at(fb, addr, *capture, layout.size, layout.align);
    }
    let entry = fl.func_addr(fb, child.entry);
    let abandon_addr = fl.func_addr(fb, child.abandon);
    let token = load_ptr(fb, token, 0);
    store(fb, token, context, PTR_SIZE);
    let scheduled = SiblingAdmission::Spawn as i64;
    let scheduled = fb.ins().icmp_imm_s(IntCC::Equal, decision, scheduled);
    fb.ins().brif(scheduled, spawn, &[], abandon, &[]);

    fb.switch_to_block(abandon);
    fb.set_cold_block(abandon);
    let function = fl.func_ref(fb, child.abandon);
    fb.ins().call(function, &[context]);
    fb.ins().jump(done, &[BlockArg::Value(null)]);

    fb.switch_to_block(spawn);
    let args = [scope, entry, context, abandon_addr, discard, propagates];
    let spawned = fl.runtime_value(fb, symbols::RT_PAR_SPAWN_OWNED, &args)?;
    fb.ins().jump(done, &[BlockArg::Value(spawned)]);

    fb.switch_to_block(inline);
    // The inline thunk consumes the same argument claims directly.
    // Its prologue copies indirect parameters before running user code.
    // Leave the outcome owned until the first read or scope teardown.
    let function = fl.cg.func_ids[&thunk];
    // A same-stack child is still a distinct logical task. It cannot
    // inherit permission to enter its parent's actor directly.
    fl.call_runtime(fb, symbols::RT_ACTOR_INLINE_ENTER, &[])?;
    let status = call_par_thunk(
        &mut fl.cg.object_module,
        fb,
        function,
        fl.cg.func_abis[&thunk].mode,
        [outcome, scope],
        captures.iter().filter_map(|capture| capture.word()),
    );
    fl.call_runtime(fb, symbols::RT_ACTOR_INLINE_EXIT, &[])?;
    let args = [scope, status, outcome, discard];
    let finished = fl.runtime_value(fb, symbols::RT_PAR_INLINE_OWNED, &args)?;
    fb.ins().jump(done, &[BlockArg::Value(finished)]);

    fb.switch_to_block(done);
    // A closed scope can also refuse a scheduled child. A failed
    // inline child has already published its error to this scope.
    // Take the MIR cleanup path even if the binding is never read.
    let Some(cancel) = call.exits.cancel else {
        let message = "par let admission requires a cancellation edge";
        return Err(fl.invalid(message, call.span));
    };
    let accepted = fb.create_block();
    fb.ins().brif(task, accepted, &[], cancel, &[]);
    fb.switch_to_block(accepted);
    call.finish(fl, fb, LoweredValue::Scalar(task))
}

/// Read a `par let` binding for the first time.
pub(super) fn join(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let task = call.word(fl, 0)?;
    let slot = fl.task_word_slot(fb);
    // The child may still be queued. Run it here instead of waiting.
    let (run, read) = (fb.create_block(), fb.create_block());
    let claim = fl.runtime_value(fb, symbols::RT_PAR_CLAIM, &[task])?;
    fb.ins().brif(claim, run, &[], read, &[]);
    fb.switch_to_block(run);
    fb.set_cold_block(run);
    call_claimed_child(fl, fb, claim)?;
    fb.ins().jump(read, &[]);

    fb.switch_to_block(read);
    let status = fl.runtime_value(fb, symbols::RT_PAR_JOIN_OWNED, &[task, slot])?;
    let outcome = load_ptr(fb, slot, 0);
    // Owned joins only return successful payloads. Propagated
    // errors have their own typed scope slot and interrupt a join.
    let (ok, invalid) = (fb.create_block(), fb.create_block());
    let cancel = call.exits.cancel.unwrap_or_else(|| fb.create_block());
    switch_status(fb, status, [ok, invalid, cancel], invalid);
    if call.exits.cancel.is_none() {
        fb.switch_to_block(cancel);
        stop_at_held_cancel(fl, fb)?;
    }

    fb.switch_to_block(ok);
    if let Some(dest) = call.dest {
        let payload = payload_addr(fb, outcome);
        let value = LoweredValue::at(fb, payload, &call.layout);
        fl.write_place(fb, dest, value, call.span)?;
    }
    let size = load(fb, types::I32, outcome, OUTCOME_PAYLOAD_SIZE_OFFSET);
    let size = fb.ins().uextend(types::I64, size);
    let size = fb.ins().iadd_imm_s(size, OUTCOME_HEADER_SIZE as i64);
    fl.call_runtime(fb, symbols::RT_FREE_RAW, &[outcome, size])?;
    fb.ins().jump(call.exits.ok, &[]);

    fb.switch_to_block(invalid);
    fb.ins().trap(TRAP_INVALID_CALL_STATUS);
    Ok(())
}

/// Call a claimed child through the [`ChildCall`] at the start of its frame.
/// Both kinds of child take words in registers. A closure's entry ignores the
/// last two.
fn call_claimed_child(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    claim: Value,
) -> Result<(), CodegenError> {
    let entry = load_ptr(fb, claim, offset_of!(ChildCall, entry));
    let args = [
        offset_of!(ChildCall, first),
        offset_of!(ChildCall, second),
        offset_of!(ChildCall, child),
        offset_of!(ChildCall, word),
    ]
    .map(|offset| load_ptr(fb, claim, offset));
    let conv = default_call_conv(fl.cg.target);
    let sig = fb.import_signature(signature::<ChildEntry<u8>>(conv));
    let inst = fb.ins().call_indirect(sig, entry, &args);
    let status = fb.inst_results(inst)[0];
    fl.call_runtime(fb, symbols::RT_CLAIM_FINISH, &[claim, status])?;
    Ok(())
}

/// Both worker entry and inline calls must set the status before handing
/// the outcome to its destructor, even when no success value was written.
fn call_par_thunk(
    module: &mut crate::lower::code_module::CodeModule<'_>,
    fb: &mut FunctionBuilder<'_>,
    thunk: ClifFuncId,
    mode: FuncAbiMode,
    [outcome, scope]: [Value; 2],
    captures: impl IntoIterator<Item = Value>,
) -> Value {
    let returns_status = mode == FuncAbiMode::ThreeExit;
    let mut args = Vec::new();
    args.extend(returns_status.then_some(outcome));
    args.push(scope);
    args.extend(captures);
    let inst = call(module, fb, thunk, &args);
    let status = if returns_status {
        fb.inst_results(inst)[0]
    } else {
        status_word(fb, CallStatus::Ok)
    };
    store(fb, status, outcome, OUTCOME_STATUS_OFFSET);
    status
}

/// The functions for one `par let` child. The entry is a [`ChildEntry`].
fn par_thunk(cg: &mut ModuleCodegen<'_>, id: FuncId) -> Result<ParThunkEntry, CodegenError> {
    if let Some(entry) = cg.par_thunk_entries.get(&id) {
        return Ok(entry.clone());
    }
    let definition = &cg.mir.functions[id.index()];
    let thunk = cg.func_ids[&id];
    let mode = cg.func_abis[&id].mode;

    let mut end = 2 * PTR_SIZE;
    let mut captures = Vec::new();
    let mut fields = Vec::new();
    for param in definition.params.iter().skip(1) {
        let ty = &definition.locals[param.index()].ty;
        let layout = cg.layouts.type_layout(cg.mir, ty);
        if !layout.is_zero_sized() {
            end = align_up(end, layout.align.max(PTR_SIZE));
        }
        fields.push((end, ty.clone()));
        let size = layout.size;
        captures.push((end, layout));
        end += size;
    }
    let context_size = align_up(end, 16);
    let result = cg.layouts.type_layout(cg.mir, &definition.return_ty);
    let (_, outcome_size) = outcome_layout(result.size.max(8), cg.func_abis[&id].err_size);

    let free = cg.ensure_known_runtime_import(symbols::RT_FREE_RAW)?;
    let enter = cg.ensure_known_runtime_import(symbols::RT_POOL_SIBLING_ENTER)?;
    let leave = cg.ensure_known_runtime_import(symbols::RT_POOL_RELEASE_SIBLING)?;
    let release = cg.ensure_known_runtime_import(symbols::RT_RC_DEC_ACYCLIC)?;
    let sig = signature::<ChildEntry<u8>>(default_call_conv(cg.target));
    let name = format!("{}$par_entry", definition.symbol);
    let module = &mut cg.object_module;
    let entry = build_local(
        module,
        &name,
        sig,
        &mut ClifOutput::Skip,
        |module, fb, params| {
            let [context, scope, _, out] = *params else {
                return Err(CodegenError::Module(format!("{name} has four parameters")));
            };
            let outcome = load_ptr(fb, context, 0);
            let token = load_ptr(fb, context, PTR_SIZE);
            call(module, fb, enter, &[token]);
            let mut args = Vec::with_capacity(captures.len());
            for (offset, layout) in &captures {
                let addr = fb.ins().iadd_imm_s(context, *offset as i64);
                args.extend(LoweredValue::at(fb, addr, layout).word());
            }
            let status = call_par_thunk(module, fb, thunk, mode, [outcome, scope], args);
            call(module, fb, leave, &[token]);
            call(module, fb, release, &[token]);
            let size = fb.ins().iconst(types::I64, context_size as i64);
            call(module, fb, free, &[context, size]);
            store(fb, outcome, out, 0);
            fb.ins().return_(&[status]);
            Ok(())
        },
    )?;
    let result = [(OUTCOME_HEADER_SIZE, definition.return_ty.clone())];
    let entry = ParThunkEntry {
        entry,
        abandon: cleanup(cg, context_size, &fields, Cleanup::Context { outcome_size })?,
        discard: cleanup(cg, outcome_size, &result, Cleanup::Outcome)?,
        context_size,
        captures,
        outcome_size,
    };
    cg.par_thunk_entries.insert(id, entry.clone());
    Ok(entry)
}

/// What frees the box of an error of type `ty`, which is `bytes` long. One
/// function serves every place that hands such an error to a scope.
fn error_cleanup(
    cg: &mut ModuleCodegen<'_>,
    bytes: usize,
    ty: &MirType,
) -> Result<ClifFuncId, CodegenError> {
    if let Some(&id) = cg.error_cleanups.get(ty) {
        return Ok(id);
    }
    let id = cleanup(cg, bytes, &[(ERROR_HEADER, ty.clone())], Cleanup::Error)?;
    cg.error_cleanups.insert(ty.clone(), id);
    Ok(id)
}

/// Each child allocation has a matching type-aware destructor. Before
/// admission, all forwarded parameters and the unused outcome are owned by
/// the context. Afterwards a completed outcome or failure owns its payload
/// until exactly one reader takes it or the enclosing scope drains.
#[derive(PartialEq)]
enum Cleanup {
    Context { outcome_size: usize },
    Outcome,
    Error,
}

fn cleanup(
    cg: &mut ModuleCodegen<'_>,
    bytes: usize,
    fields: &[(usize, MirType)],
    kind: Cleanup,
) -> Result<ClifFuncId, CodegenError> {
    let free = cg.ensure_known_runtime_import(symbols::RT_FREE_RAW)?;
    let abandon = cg.ensure_known_runtime_import(symbols::RT_POOL_ABANDON_SIBLING)?;
    let [acyclic, cyclic] = RELEASE;
    let cyclic = cg.ensure_known_runtime_import(cyclic)?;
    let acyclic = cg.ensure_known_runtime_import(acyclic)?;
    let conv = default_call_conv(cg.target);
    let sig = match kind {
        Cleanup::Context { .. } => signature::<Abandon>(conv),
        Cleanup::Outcome | Cleanup::Error => signature::<Discard>(conv),
    };
    let id = cg.object_module.declare_anonymous_function(&sig)?;
    let (mir, layouts) = (cg.mir, &mut cg.layouts);
    build(
        &mut cg.object_module,
        id,
        format_args!("par_cleanup_{id}"),
        sig,
        &mut ClifOutput::Skip,
        |module, fb, params| {
            let base = params[0];
            let done = fb.create_block();
            if kind == Cleanup::Outcome {
                // On cancellation or propagated failure the success payload
                // was never initialized. The error has its own allocation.
                let success = fb.create_block();
                let status = load(fb, types::I8, base, OUTCOME_STATUS_OFFSET);
                branch_on(fb, status, CallStatus::Ok, success, done);
                fb.switch_to_block(success);
            }
            for (offset, ty) in fields {
                if ty.needs_arc(mir) {
                    let addr = fb.ins().iadd_imm_s(base, *offset as i64);
                    emit_walk_arc_value(fb, mir, layouts, addr, ty, &mut |fb, value, cycle| {
                        call(module, fb, if cycle { cyclic } else { acyclic }, &[value]);
                    });
                }
            }
            fb.ins().jump(done, &[]);
            fb.switch_to_block(done);
            if let Cleanup::Context { outcome_size } = kind {
                let token = load_ptr(fb, base, PTR_SIZE);
                call(module, fb, abandon, &[token]);
                call(module, fb, acyclic, &[token]);
                let outcome = load_ptr(fb, base, 0);
                let size = fb.ins().iconst(types::I64, outcome_size as i64);
                call(module, fb, free, &[outcome, size]);
            }
            let size = fb.ins().iconst(types::I64, bytes as i64);
            call(module, fb, free, &[base, size]);
            fb.ins().return_(&[]);
            Ok(())
        },
    )
}
