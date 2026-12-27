//! Keep the source of a wait with the turn. Direct calls pass an immutable
//! site descriptor to a private entry point. Calling through a witness or
//! function pointer uses the unchanged Finch ABI and the method's location.
use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, Value, types};
use cranelift_frontend::FunctionBuilder;
use cranelift_module::FuncId as ClifFuncId;
use cranelift_object::ObjectModule;
use finch_diagnostics::Span;
use finch_mir::MirFunction;

use super::ModuleCodegen;
use super::emit::{ClifOutput, build_passage, call, constant, data_addr};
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
        let site = self.actor_site_text(method, span);
        self.static_diagnostic_bytes(fb, site)
    }

    fn actor_site_text(&self, method: &str, span: Span) -> String {
        if let Some((file, loc)) = self.source_map.and_then(|map| map.lookup_span_start(span)) {
            format!("{method} at {}:{loc}", file.name())
        } else {
            format!("{method} (file {} byte {})", span.file.0, span.start.0)
        }
    }

    /// The file and line of a call that waits for a lock. The text is an exact
    /// copy of a `String`, so the runtime need not check it.
    pub(super) fn call_site(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        span: Span,
    ) -> Result<[Value; 2], CodegenError> {
        let site = match self.source_map.and_then(|map| map.lookup_span_start(span)) {
            Some((file, loc)) => format!("{}:{loc}", file.name()),
            None => format!("file {} byte {}", span.file.0, span.start.0),
        };
        self.static_diagnostic_bytes(fb, site)
    }

    pub(super) fn static_diagnostic_bytes(
        &mut self,
        fb: &mut FunctionBuilder<'_>,
        site: String,
    ) -> Result<[Value; 2], CodegenError> {
        static_text(&mut self.object_module, fb, site)
    }

    pub(super) fn actor_bridge(
        &mut self,
        method: &MirFunction,
        body: ClifFuncId,
    ) -> Result<(), CodegenError> {
        let site = self.actor_site_text(&method.symbol, method.span);
        let sig = self.func_abis[&method.id].signature.clone();
        let id = self.func_ids[&method.id];
        let output = &mut ClifOutput::Skip;
        let module = &mut self.object_module;
        let passed = &mut self.descriptors.passed;
        build_passage(
            module,
            id,
            &method.symbol,
            sig,
            output,
            passed,
            |module, fb, args| {
                let mut args = args.to_vec();
                args.extend(static_text(module, fb, site)?);
                let inst = call(module, fb, body, &args);
                let result = fb.inst_results(inst).to_vec();
                fb.ins().return_(&result);
                Ok(())
            },
        )?;
        Ok(())
    }
}

/// The address and length of text in the object file.
fn static_text(
    module: &mut ObjectModule,
    fb: &mut FunctionBuilder<'_>,
    text: String,
) -> Result<[Value; 2], CodegenError> {
    let len = text.len() as i64;
    let id = constant(module, None, 1, text.into_bytes(), &[], &[])?;
    Ok([data_addr(module, fb, id), fb.ins().iconst(types::I64, len)])
}
