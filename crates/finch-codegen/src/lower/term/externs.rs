//! Calls to C functions whose signature follows from the declaration or
//! from the call itself.

use cranelift_codegen::ir::{InstBuilder, types};
use cranelift_frontend::FunctionBuilder;
use finch_abi::symbols;

use super::{Call, dispatch_status, push_marshaled_args};
use crate::error::CodegenError;
use crate::layout::StorageRepr;
use crate::lower::func::{FuncLowering, LoweredValue};
use crate::lower::rust_bridge;

pub(super) fn lower(
    fl: &mut FuncLowering<'_, '_, '_>,
    fb: &mut FunctionBuilder<'_>,
    name: &str,
    call: &Call<'_>,
    runtime: bool,
) -> Result<(), CodegenError> {
    let span = call.span;
    if !runtime && let Some(abi) = fl.cg.mir.rust_functions.get(name) {
        let cancel = call.exits.cancel;
        let result = rust_bridge::lower(fl, fb, name, abi, call.args, &call.ty, cancel, span)?;
        if let Some(dest) = call.dest {
            fl.write_place(fb, dest, result, span)?;
        }
        fb.ins().jump(call.exits.ok, &[]);
        return Ok(());
    }

    let Some(&id) = fl.cg.extern_funcs.get(name) else {
        let message = format!("missing import declaration for `{name}`");
        return Err(fl.invalid(message, span));
    };
    let function = fl.func_ref(fb, id);
    let sig = &fb.func.dfg.signatures[fb.func.dfg.ext_funcs[function].signature];
    let params = sig.params.len();
    let returns_status = matches!(sig.returns.as_slice(), [ret] if ret.value_type == types::I8);
    // The signature is the one that infer_extern_signature chose. A
    // zero-sized operand has no parameter there.
    let returns_nothing = sig.returns.is_empty();

    let mut args = Vec::with_capacity(params);
    let buffer = matches!(call.layout.repr, StorageRepr::Memory { .. }) && returns_nothing;
    let buffer = buffer.then(|| fl.call_result_word_slot(fb, &call.layout));
    args.extend(buffer);
    push_marshaled_args(fl, fb, call.args, &mut args);
    if args.len() != params {
        let message = format!("`{name}` takes {params} arguments, found {}", args.len());
        return Err(fl.invalid(message, span));
    }

    // MIR keeps the source span. Materialize a stable file path and
    // the original line here, where the source map is available.
    if runtime
        && matches!(
            name,
            symbols::RT_ASSERT_FAIL
                | symbols::RT_PRECONDITION_FAIL
                | symbols::RT_TEST_NOTE
                | symbols::RT_TEST_REQUIRE
        )
        && let Some((file, loc)) = fl.cg.source_map.and_then(|map| map.lookup_span_start(span))
        && let [.., file_ptr, file_len, line] = args.as_mut_slice()
    {
        [*file_ptr, *file_len] = fl.cg.static_diagnostic_bytes(fb, file.name().to_owned())?;
        *line = fb.ins().iconst(types::I32, loc.line as i64);
    }

    let inst = fb.ins().call(function, &args);
    let result = fb.inst_results(inst).first().copied();
    let has_edges = call.exits.err.is_some() || call.exits.cancel.is_some();
    match (buffer, result) {
        (Some(buffer), _) => call.finish_from(fl, fb, buffer),
        (None, Some(status))
            if has_edges
                && returns_status
                && (call.dest.is_none() || call.layout.is_zero_sized()) =>
        {
            dispatch_status(fl, fb, status, call.exits)
        }
        (None, Some(result)) => call.finish(fl, fb, LoweredValue::Scalar(result)),
        (None, None) => call.finish(fl, fb, LoweredValue::ZeroSized),
    }
}
