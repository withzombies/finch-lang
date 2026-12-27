//! Service calls share a three-way exit and write directly into a typed
//! result slot. Cancellation never exposes the partially written result.

use cranelift_codegen::ir::{InstBuilder, condcodes::IntCC, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::prelude_cases::StartupErrorCase;
use finch_abi::status::SERVICE_FACTORY_ERROR;
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_mir::{MirModule, MirType, RES_ERR_TAG, RES_OK_TAG};

use super::boundary::store_tag;
use super::status::dispatch_status;
use super::{Call, Exits, callbacks};
use crate::error::CodegenError;
use crate::layout::FieldLayout;
use crate::lower::emit::{alloc_temp_slot, load, store};
use crate::lower::func::FuncLowering;

/// The payloads of the two cases of a service error.
fn fields(
    fl: &mut FuncLowering<'_, '_, '_>,
    ty: &MirType,
    span: Span,
) -> Result<[FieldLayout; 2], CodegenError> {
    let mut find = || -> Option<[FieldLayout; 2]> {
        let MirType::Enum(id) = ty else {
            return None;
        };
        let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *id);
        let field = |tag| match layout.variant_by_tag(tag)?.fields.as_slice() {
            [field] => Some(field.clone()),
            _ => None,
        };
        Some([field(0)?, field(1)?])
    };
    let found = find();
    found.ok_or_else(|| {
        let message = format!("expected two single-payload cases in service error, got {ty:?}");
        fl.invalid(message, span)
    })
}

/// What `.ok` and `.err` of a `Result` hold.
fn result_fields(
    fl: &mut FuncLowering<'_, '_, '_>,
    ty: &MirType,
    span: Span,
) -> Result<[FieldLayout; 2], CodegenError> {
    let found = fl.cg.layouts.result_layout(fl.cg.mir, ty);
    let found = found.map(|layout| [layout.ok, layout.err]);
    found.ok_or_else(|| {
        fl.invalid(
            format!("expected a Result in service call, got {ty:?}"),
            span,
        )
    })
}

/// The types whose tables a service call passes to the runtime: the result
/// of the callback, because every reply crosses a typed slot, and for a
/// factory the payload of each case of that result, because the runtime
/// moves the active one into its own slot.
fn element_types(module: &MirModule, name: &str, callback: &MirType) -> Vec<MirType> {
    let MirType::Closure { ret, .. } = callback else {
        return Vec::new();
    };
    let mut types = vec![(**ret).clone()];
    if name == symbols::RT_SERVICE_SERVE
        && let MirType::Enum(id) = **ret
        && let Some(result) = module.enum_def(id)
    {
        let cases = result.variants.iter();
        types.extend(cases.flat_map(|case| &case.fields).cloned());
    }
    types
}

pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    call: &Call<'_>,
) -> Result<(), CodegenError> {
    let span = call.span;
    let invalid = |fl: &FuncLowering<'_, '_, '_>| {
        fl.invalid(format!("invalid arguments or destination for {name}"), span)
    };
    if call.dest.is_none() {
        return Err(invalid(fl));
    }
    let (scope, client, callback) = match (name, call.args) {
        (symbols::RT_SERVICE_SERVE, [scope, client, factory]) => (Some(scope), client, factory),
        (symbols::RT_SERVICE_CALL, [client, work]) => (None, client, work),
        _ => return Err(invalid(fl)),
    };
    let MirType::Closure { params, ret, .. } = &callback.1 else {
        return Err(invalid(fl));
    };
    if params.len() != usize::from(scope.is_none()) {
        return Err(invalid(fl));
    }
    let tables = element_types(fl.cg.mir, name, &callback.1);
    let Some((returned, payloads)) = tables.split_first() else {
        return Err(invalid(fl));
    };
    let client = fl.expect_scalar(client.0, "service handle", span)?;
    let [reply, error] = result_fields(fl, &call.ty, span)?;
    let callback = callbacks::transfer(fl, fb, callback.0, &callback.1, span)?;
    let (thunk, env) = (callback.function, callback.environment);
    let return_ops = fl.elem_ops(fb, returned)?;
    let (_, result) = alloc_temp_slot(fb, call.layout.size, call.layout.align);
    let (_, kind) = alloc_temp_slot(fb, 1, 1);
    let error_ptr = fb.ins().iadd_imm_s(result, error.offset as i64);

    let (status, startup) = if let Some(scope) = scope {
        let scope = fl.expect_scalar(scope.0, "service scope", span)?;
        let [state, failure] = result_fields(fl, ret, span)?;
        let [service, initialization] = fields(fl, &error.ty, span)?;
        // The tables follow the cases in the order of their tags.
        let [state_ty, failure_ty] = payloads else {
            return Err(invalid(fl));
        };
        if [state_ty, failure_ty] != [&state.ty, &failure.ty]
            || failure.ty != initialization.ty
            || state.offset != failure.offset
        {
            let message = "factory result and startup error layouts disagree";
            return Err(fl.invalid(message, span));
        }
        let offset = fb.ins().iconst(types::I64, state.offset as i64);
        let state_ops = fl.elem_ops(fb, state_ty)?;
        let error_ops = fl.elem_ops(fb, failure_ty)?;
        let payload = fb.ins().iadd_imm_s(error_ptr, initialization.offset as i64);
        let args = [
            client, scope, thunk, env, return_ops, offset, state_ops, error_ops, kind, payload,
        ];
        let status = fl.runtime_value(fb, symbols::RT_SERVICE_SERVE_CLOSURE, &args)?;
        (status, Some(service.offset))
    } else {
        let payload = fb.ins().iadd_imm_s(result, reply.offset as i64);
        let args = [client, thunk, env, return_ops, payload, kind];
        let status = fl.runtime_value(fb, symbols::RT_SERVICE_CALL_CLOSURE, &args)?;
        (status, None)
    };

    let success = fb.create_block();
    let failure = fb.create_block();
    let write = fb.create_block();
    let exits = Exits {
        ok: success,
        err: Some(failure),
        cancel: call.exits.cancel,
    };
    dispatch_status(fl, fb, status, exits)?;

    fb.switch_to_block(success);
    store_tag(fb, result, RES_OK_TAG);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(failure);
    store_tag(fb, result, RES_ERR_TAG);
    let code = load(fb, types::I8, kind, 0);
    let service_error = if let Some(offset) = startup {
        let init_failed = fb
            .ins()
            .icmp_imm_s(IntCC::Equal, code, i64::from(SERVICE_FACTORY_ERROR));
        let init_case = fb.create_block();
        let service_case = fb.create_block();
        fb.ins()
            .brif(init_failed, init_case, &[], service_case, &[]);
        fb.switch_to_block(init_case);
        // The runtime already transferred the initialization payload.
        store_tag(fb, error_ptr, StartupErrorCase::Initialization.tag());
        fb.ins().jump(write, &[]);
        fb.switch_to_block(service_case);
        store_tag(fb, error_ptr, StartupErrorCase::Service.tag());
        fb.ins().iadd_imm_s(error_ptr, offset as i64)
    } else {
        error_ptr
    };
    // Runtime service errors are one-based. Finch enum tags start at zero.
    let tag = fb.ins().iadd_imm_s(code, -1);
    let tag = fb.ins().uextend(types::I32, tag);
    store(fb, tag, service_error, 0);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(write);
    call.finish_from(fl, fb, result)
}
