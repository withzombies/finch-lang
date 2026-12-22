//! Service calls share a three-way exit and write directly into a typed
//! result slot. Cancellation never exposes the partially written result.

use super::{
    Block, Capture, CodegenError, FuncLowering, FunctionBuilder, InstBuilder, IntCC, LoweredValue,
    MemFlagsData, MirType, Place, Span, TypeLayout, Value, dispatch_status_only, elem_ops_ptr,
    pack_slot_closure, symbols, types,
};
use crate::layout::FieldLayout;
use finch_abi::status::SERVICE_FACTORY_ERROR;

fn fields(
    fl: &mut FuncLowering<'_, '_, '_>,
    ty: &MirType,
    span: Span,
) -> Result<[FieldLayout; 2], CodegenError> {
    let invalid = || CodegenError::InvalidMir {
        function: fl.mir_fn.symbol.clone(),
        message: format!("expected two single-payload cases in service result, got {ty:?}"),
        span,
    };
    let MirType::Enum(id) = ty else {
        return Err(invalid());
    };
    let layout = fl.cg.layouts.enum_layout(fl.cg.mir, *id);
    let field = |tag| {
        layout
            .variant_by_tag(tag)
            .and_then(|v| match v.fields.as_slice() {
                [field] => Some(field.clone()),
                _ => None,
            })
            .ok_or_else(invalid)
    };
    Ok([field(0)?, field(1)?])
}

fn store_tag(fb: &mut FunctionBuilder<'_>, slot: Value, tag: i64) {
    let value = fb.ins().iconst(types::I32, tag);
    fb.ins().store(MemFlagsData::trusted(), value, slot, 0);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    args: &[(LoweredValue, MirType)],
    dest: Option<&Place>,
    dest_ty: &MirType,
    dest_layout: &TypeLayout,
    ok_bb: Block,
    cancel_bb: Option<Block>,
    span: Span,
) -> Result<(), CodegenError> {
    let invalid = || CodegenError::InvalidMir {
        function: fl.mir_fn.symbol.clone(),
        message: format!("invalid arguments or destination for {name}"),
        span,
    };
    let place = dest.ok_or_else(invalid)?;
    let (scope, client, callback) = match (name, args) {
        (symbols::RT_SERVICE_SERVE, [scope, client, factory]) => (Some(scope), client, factory),
        (symbols::RT_SERVICE_CALL, [client, work]) => (None, client, work),
        _ => return Err(invalid()),
    };
    let MirType::Closure { params, ret, .. } = &callback.1 else {
        return Err(invalid());
    };
    if params.len() != usize::from(scope.is_none()) {
        return Err(invalid());
    }
    let client = fl.expect_scalar(client.0, "service handle", span)?;
    let [reply, error] = fields(fl, dest_ty, span)?;
    let (thunk, env, _) =
        pack_slot_closure(fl, fb, callback.0, &callback.1, Capture::Transfer, span)?;
    let return_ops = elem_ops_ptr(fl, fb, ret, span)?;
    let (_, result) = FuncLowering::alloc_temp_slot(fb, dest_layout.size, dest_layout.align);
    let (_, kind) = FuncLowering::alloc_temp_slot(fb, 1, 1);
    let error_ptr = fb.ins().iadd_imm_s(result, error.offset as i64);

    let (call, startup) = if let Some(scope) = scope {
        let scope = fl.expect_scalar(scope.0, "service scope", span)?;
        let [state, failure] = fields(fl, ret, span)?;
        let [service, initialization] = fields(fl, &error.ty, span)?;
        if failure.ty != initialization.ty || state.offset != failure.offset {
            return Err(CodegenError::InvalidMir {
                function: fl.mir_fn.symbol.clone(),
                message: "factory result and startup error layouts disagree".into(),
                span,
            });
        }
        let offset = fb.ins().iconst(types::I64, state.offset as i64);
        let state_ops = elem_ops_ptr(fl, fb, &state.ty, span)?;
        let error_ops = elem_ops_ptr(fl, fb, &failure.ty, span)?;
        let payload = fb.ins().iadd_imm_s(error_ptr, initialization.offset as i64);
        let entry = fl.runtime_func_ref(fb, symbols::RT_SERVICE_SERVE_CLOSURE)?;
        let call = fb.ins().call(
            entry,
            &[
                client, scope, thunk, env, return_ops, offset, state_ops, error_ops, kind, payload,
            ],
        );
        (call, Some(service.offset))
    } else {
        let payload = fb.ins().iadd_imm_s(result, reply.offset as i64);
        let entry = fl.runtime_func_ref(fb, symbols::RT_SERVICE_CALL_CLOSURE)?;
        let call = fb
            .ins()
            .call(entry, &[client, thunk, env, return_ops, payload, kind]);
        (call, None)
    };

    let status = fb.inst_results(call)[0];
    let success = fb.create_block();
    let failure = fb.create_block();
    let write = fb.create_block();
    dispatch_status_only(fb, status, success, Some(failure), cancel_bb);

    fb.switch_to_block(success);
    store_tag(fb, result, 0);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(failure);
    store_tag(fb, result, 1);
    let code = fb.ins().load(types::I8, MemFlagsData::trusted(), kind, 0);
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
        store_tag(fb, error_ptr, 1);
        fb.ins().jump(write, &[]);
        fb.switch_to_block(service_case);
        store_tag(fb, error_ptr, 0);
        fb.ins().iadd_imm_s(error_ptr, offset as i64)
    } else {
        error_ptr
    };
    // Runtime service errors are one-based. Finch enum tags start at zero.
    let tag = fb.ins().iadd_imm_s(code, -1);
    let tag = fb.ins().uextend(types::I32, tag);
    fb.ins()
        .store(MemFlagsData::trusted(), tag, service_error, 0);
    fb.ins().jump(write, &[]);

    fb.switch_to_block(write);
    fl.write_place(
        fb,
        place,
        LoweredValue::Addr {
            addr: result,
            size: dest_layout.size,
            align: dest_layout.align,
        },
        span,
    )?;
    fb.ins().jump(ok_bb, &[]);
    Ok(())
}
