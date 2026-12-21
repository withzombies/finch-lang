//! Complete a generated function in one place. CLIF text is a debug output.
//! The verifier runs even when the caller requests only native code.

use std::fmt::Display;

use cranelift_codegen::{Context, verify_function};
use cranelift_module::{FuncId, Module};
use cranelift_object::ObjectModule;

use crate::error::CodegenError;

/// A direct call to `lower_function` requests one body. A module dump also
/// records names for the descriptor hooks, Finch functions and entry points.
pub(crate) enum ClifOutput<'a> {
    Skip,
    Body(&'a mut String),
    Named(&'a mut Vec<(String, String)>),
}

pub(crate) fn define_checked(
    module: &mut ObjectModule,
    id: FuncId,
    symbol: impl Display,
    ctx: &mut Context,
    output: &mut ClifOutput<'_>,
) -> Result<FuncId, CodegenError> {
    define_body(
        module,
        id,
        symbol,
        ctx,
        output,
        &mut super::stack::FrameCosts::default(),
    )?;
    Ok(id)
}

pub(super) fn define_body(
    module: &mut ObjectModule,
    id: FuncId,
    symbol: impl Display,
    ctx: &mut Context,
    output: &mut ClifOutput<'_>,
    costs: &mut super::stack::FrameCosts,
) -> Result<FuncId, CodegenError> {
    verify_function(&ctx.func, module.isa()).map_err(|err| CodegenError::ClifVerify {
        symbol: symbol.to_string(),
        details: err.to_string(),
        clif: ctx.func.display().to_string(),
    })?;

    // Capture before define_function runs Cranelift's optimization passes.
    match output {
        ClifOutput::Skip => {}
        ClifOutput::Body(text) => **text = ctx.func.display().to_string(),
        ClifOutput::Named(dumps) => {
            dumps.push((symbol.to_string(), ctx.func.display().to_string()))
        }
    }
    super::stack::define(module, id, ctx, costs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OptLevel, build_object_module, host_target};
    use cranelift_codegen::ir::{AbiParam, InstBuilder, types};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::Linkage;

    #[test]
    fn verification_failure_keeps_the_body_when_dumps_are_off() {
        let mut module = build_object_module("verify", host_target().unwrap(), OptLevel::None)
            .expect("host object module");
        let mut ctx = module.make_context();
        let mut builder_ctx = FunctionBuilderContext::new();
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder_ctx);
        let bb = fb.create_block();
        fb.switch_to_block(bb);
        fb.seal_block(bb);
        fb.ins().return_(&[]);
        fb.finalize(module.target_config());
        // Give a void body a non-void signature after construction so that
        // only the verifier, independent of builder debug checks, rejects it.
        ctx.func.signature.returns.push(AbiParam::new(types::I32));
        let id = module
            .declare_function("broken", Linkage::Local, &ctx.func.signature)
            .unwrap();
        let original = ctx.func.display().to_string();

        let error = define_checked(&mut module, id, "broken", &mut ctx, &mut ClifOutput::Skip)
            .expect_err("missing return value");
        let CodegenError::ClifVerify {
            symbol,
            details,
            clif,
        } = error
        else {
            panic!("expected a CLIF verification diagnostic, got {error}");
        };
        assert_eq!(symbol, "broken");
        assert!(!details.is_empty());
        assert_eq!(clif, original);
    }
}
