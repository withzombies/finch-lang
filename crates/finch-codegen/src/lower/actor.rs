//! Keep the source of a wait with the turn. Direct calls pass an immutable
//! site descriptor to a private entry point. Calling through a witness or
//! function pointer uses the unchanged Finch ABI and the method's location.
use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, Value, types};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, FuncId as ClifFuncId, Module};
use finch_diagnostics::Span;
use finch_mir::MirFunction;

use super::ModuleCodegen;
use super::emit::{ClifOutput, define_checked};
use crate::{error::CodegenError, layout::PTR_CLIF_TYPE};

pub(super) fn with_site(mut signature: Signature) -> Signature {
    signature.params.push(AbiParam::new(PTR_CLIF_TYPE));
    signature.params.push(AbiParam::new(types::I64));
    signature
}

impl ModuleCodegen<'_> {
    /// Bytes live in the object file for the full request lifetime, even
    /// when a green thread parks or the owner migrates to another worker.
    pub(super) fn actor_site(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        method: &str,
        span: Span,
    ) -> Result<[Value; 2], CodegenError> {
        let site = if let Some((file, loc)) =
            self.source_map.and_then(|map| map.lookup_span_start(span))
        {
            format!("{method} at {}:{loc}", file.name())
        } else {
            format!("{method} (file {} byte {})", span.file.0, span.start.0)
        };
        self.static_diagnostic_bytes(fb, site)
    }

    pub(super) fn static_diagnostic_bytes(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        site: String,
    ) -> Result<[Value; 2], CodegenError> {
        let id = self
            .object_module
            .declare_anonymous_data(false, false)
            .map_err(|e| CodegenError::Module(e.to_string()))?;
        let len = site.len();
        let mut desc = DataDescription::new();
        desc.set_align(1);
        desc.define(site.into_bytes().into_boxed_slice());
        self.object_module
            .define_data(id, &desc)
            .map_err(|e| CodegenError::Module(e.to_string()))?;
        let gv = self.object_module.declare_data_in_func(id, fb.func);
        Ok([
            fb.ins().symbol_value(PTR_CLIF_TYPE, gv),
            fb.ins().iconst(types::I64, len as i64),
        ])
    }

    pub(super) fn actor_bridge(
        &mut self,
        method: &MirFunction,
        body: ClifFuncId,
    ) -> Result<(), CodegenError> {
        let mut ctx = self.object_module.make_context();
        ctx.func.signature = self.func_abis[&method.id].signature.clone();
        let mut fb_ctx = FunctionBuilderContext::new();
        {
            let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
            let entry = fb.create_block();
            fb.append_block_params_for_function_params(entry);
            fb.switch_to_block(entry);
            let mut args = fb.block_params(entry).to_vec();
            args.extend(self.actor_site(&mut fb, &method.symbol, method.span)?);
            let reference = self.object_module.declare_func_in_func(body, fb.func);
            let call = fb.ins().call(reference, &args);
            let result = fb.inst_results(call).to_vec();
            fb.ins().return_(&result);
            fb.seal_all_blocks();
            fb.finalize(self.object_module.target_config());
        }
        define_checked(
            &mut self.object_module,
            self.func_ids[&method.id],
            &method.symbol,
            &mut ctx,
            &mut ClifOutput::Skip,
        )?;
        Ok(())
    }
}
