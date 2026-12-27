//! Declare, build and complete generated functions and constants in one
//! place. CLIF text is a debug output. The verifier runs even when the
//! caller requests only native code.

use std::fmt::Display;
use std::mem::offset_of;

use cranelift_codegen::Context;
use cranelift_codegen::ir::{
    AbiParam, ExtFuncData, ExternalName, InstBuilder, LibCall, MemFlagsData, Signature, StackSlot,
    StackSlotData, StackSlotKind, Type, Value, types,
};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, DataId, FuncId, Linkage, Module};
use finch_abi::{
    BufferHeader, OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET, ObjHeader, UNCOUNTED, symbols,
};

use super::code_module::CodeModule;
use super::report::Report;
use super::stack::Body;
use crate::abi::known_runtime_signature;
use crate::error::CodegenError;
use crate::layout::{CLOSURE_ENV_OFFSET, PTR_ALIGN, PTR_CLIF_TYPE, PTR_SIZE, TypeLayout, align_up};

/// A module dump records the text of every function under its name: the
/// descriptor hooks, Finch functions and entry points.
pub(crate) enum ClifOutput<'a> {
    Skip,
    Named(&'a mut Vec<(String, String)>),
}

impl ClifOutput<'_> {
    /// The text of a function before Cranelift optimizes it.
    pub(crate) fn keep(&mut self, symbol: &str, ctx: &Context) {
        if let Self::Named(dumps) = self {
            dumps.push((symbol.to_owned(), ctx.func.display().to_string()));
        }
    }
}

pub(crate) fn signature(conv: CallConv, params: &[Type], results: &[Type]) -> Signature {
    let slots = |types: &[Type]| types.iter().copied().map(AbiParam::new).collect();
    Signature {
        params: slots(params),
        returns: slots(results),
        call_conv: conv,
    }
}

/// The signature that `finch-abi` records for a function of the runtime.
pub(crate) fn runtime_signature(conv: CallConv, name: &str) -> Result<Signature, CodegenError> {
    known_runtime_signature(name, conv)
        .ok_or_else(|| CodegenError::Module(format!("missing runtime signature for {name}")))
}

/// Import a function of the runtime by name. Cranelift returns the same ID
/// each time.
pub(crate) fn import_runtime(
    module: &mut CodeModule<'_>,
    conv: CallConv,
    name: &str,
) -> Result<FuncId, CodegenError> {
    let sig = runtime_signature(conv, name)?;
    Ok(module.declare_function(name, Linkage::Import, &sig)?)
}

/// Build and define the function `id`. The body starts in the entry block,
/// gets the parameters and must end every block it opens.
pub(crate) fn build(
    module: &mut CodeModule<'_>,
    id: FuncId,
    symbol: impl Display,
    sig: Signature,
    output: &mut ClifOutput<'_>,
    body: impl FnOnce(
        &mut CodeModule<'_>,
        &mut FunctionBuilder<'_>,
        &[Value],
    ) -> Result<(), CodegenError>,
) -> Result<FuncId, CodegenError> {
    let ctx = body_of(module, sig, body)?;
    define(module, id, symbol, ctx, output, Report::None)
}

/// [`build`] a function of the compiler that Finch code calls and that calls
/// Finch code.
pub(crate) fn build_passage(
    module: &mut CodeModule<'_>,
    id: FuncId,
    symbol: impl Display,
    sig: Signature,
    output: &mut ClifOutput<'_>,
    body: impl FnOnce(
        &mut CodeModule<'_>,
        &mut FunctionBuilder<'_>,
        &[Value],
    ) -> Result<(), CodegenError>,
) -> Result<FuncId, CodegenError> {
    let ctx = body_of(module, sig, body)?;
    define(module, id, symbol, ctx, output, Report::Passage)
}

/// The return addresses in a function that nobody wrote.
#[derive(Debug)]
pub(crate) struct CallSites<F> {
    pub(crate) function: F,
    pub(crate) returns: Vec<u32>,
    /// It starts a function on a new stack.
    pub(crate) on_new_stack: bool,
}

impl<F> CallSites<F> {
    pub(crate) fn with_ids<G>(self, id: impl Fn(F) -> G) -> CallSites<G> {
        CallSites {
            function: id(self.function),
            returns: self.returns,
            on_new_stack: self.on_new_stack,
        }
    }
}

fn body_of(
    module: &mut CodeModule<'_>,
    sig: Signature,
    body: impl FnOnce(
        &mut CodeModule<'_>,
        &mut FunctionBuilder<'_>,
        &[Value],
    ) -> Result<(), CodegenError>,
) -> Result<Context, CodegenError> {
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    let mut builder = FunctionBuilderContext::new();
    let mut fb = FunctionBuilder::new(&mut ctx.func, &mut builder);
    let entry = fb.create_block();
    fb.append_block_params_for_function_params(entry);
    fb.switch_to_block(entry);
    let params = fb.block_params(entry).to_vec();
    body(module, &mut fb, &params)?;
    fb.seal_all_blocks();
    fb.finalize(module.target_config());
    Ok(ctx)
}

/// [`build`] a function that only this object file calls.
pub(crate) fn build_local(
    module: &mut CodeModule<'_>,
    symbol: &str,
    sig: Signature,
    output: &mut ClifOutput<'_>,
    body: impl FnOnce(
        &mut CodeModule<'_>,
        &mut FunctionBuilder<'_>,
        &[Value],
    ) -> Result<(), CodegenError>,
) -> Result<FuncId, CodegenError> {
    let id = module.declare_function(symbol, Linkage::Local, &sig)?;
    build(module, id, symbol, sig, output, body)
}

/// Call `id` from a function under construction. All calls to `id` in a
/// function share one import.
pub(crate) fn call(
    module: &mut CodeModule<'_>,
    fb: &mut FunctionBuilder<'_>,
    id: FuncId,
    args: &[Value],
) -> cranelift_codegen::ir::Inst {
    let names = fb.func.params.user_named_funcs();
    let mut imports = fb.func.dfg.ext_funcs.iter();
    let known = imports.find(|(_, import)| {
        matches!(import.name, ExternalName::User(name)
            if names.get(name).is_some_and(|name| name.index == id.as_u32()))
    });
    let reference = match known {
        Some((reference, _)) => reference,
        None => module.declare_func_in_func(id, fb.func),
    };
    fb.ins().call(reference, args)
}

/// Define a read-only constant. Without a symbol it is anonymous. The word
/// at each given offset holds the address of a function or other constant.
pub(crate) fn constant(
    module: &mut CodeModule<'_>,
    symbol: Option<&str>,
    align: usize,
    bytes: Vec<u8>,
    functions: &[(usize, FuncId)],
    constants: &[(usize, DataId)],
) -> Result<DataId, CodegenError> {
    let id = match symbol {
        Some(symbol) => module.declare_data(symbol, Linkage::Local, false, false)?,
        None => module.declare_anonymous_data(false, false)?,
    };
    define_data(module, id, align, bytes, functions, constants)?;
    Ok(id)
}

/// A read-only buffer that lasts as long as the program and that no task owns.
///
/// Its count is `UNCOUNTED`, so retaining and releasing it write nothing and an
/// edit copies it. It can be in read-only `.data.rel.ro` / `__DATA_CONST`.
pub(crate) fn static_buffer(
    module: &mut CodeModule<'_>,
    symbol: &str,
    descriptor: DataId,
    [length, align]: [usize; 2],
    contents: &[u8],
) -> Result<DataId, CodegenError> {
    let align = align.max(align_of::<BufferHeader>());
    let start = BufferHeader::data_offset(align);
    let mut bytes = vec![0; start];
    let mut word = |offset: usize, value: usize| {
        bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    };
    word(offset_of!(ObjHeader, count), UNCOUNTED as usize);
    word(offset_of!(BufferHeader, len), length);
    word(offset_of!(BufferHeader, cap), length);
    bytes.extend_from_slice(contents);
    let id = module.declare_data(symbol, Linkage::Local, false, false)?;
    let descriptor = [(offset_of!(ObjHeader, tagged_desc), descriptor)];
    define_data(module, id, align, bytes, &[], &descriptor)?;
    Ok(id)
}

fn define_data(
    module: &mut CodeModule<'_>,
    id: DataId,
    align: usize,
    bytes: Vec<u8>,
    functions: &[(usize, FuncId)],
    constants: &[(usize, DataId)],
) -> Result<(), CodegenError> {
    let mut data = DataDescription::new();
    data.set_align(align as u64);
    // Zeroed bytes need this too. A Mach-O zero-fill section has no relocations.
    data.define(bytes.into_boxed_slice());
    for &(offset, function) in functions {
        let reference = module.declare_func_in_data(function, &mut data);
        data.write_function_addr(offset as u32, reference);
    }
    for &(offset, constant) in constants {
        let reference = module.declare_data_in_data(constant, &mut data);
        data.write_data_addr(offset as u32, reference, 0);
    }
    module.define_data(id, &data)?;
    Ok(())
}

/// The address of static data as a value.
pub(crate) fn data_addr(
    module: &mut CodeModule<'_>,
    fb: &mut FunctionBuilder<'_>,
    id: DataId,
) -> Value {
    let reference = module.declare_data_in_func(id, fb.func);
    fb.ins().symbol_value(PTR_CLIF_TYPE, reference)
}

/// Load from memory that Finch owns, which is always aligned and mapped.
pub(crate) fn load(fb: &mut FunctionBuilder<'_>, ty: Type, addr: Value, offset: usize) -> Value {
    fb.ins()
        .load(ty, MemFlagsData::trusted(), addr, offset as i32)
}

pub(crate) fn load_ptr(fb: &mut FunctionBuilder<'_>, addr: Value, offset: usize) -> Value {
    load(fb, PTR_CLIF_TYPE, addr, offset)
}

pub(crate) fn store(fb: &mut FunctionBuilder<'_>, value: Value, addr: Value, offset: usize) {
    fb.ins()
        .store(MemFlagsData::trusted(), value, addr, offset as i32);
}

/// Store a constant of the given type.
pub(crate) fn store_const(
    fb: &mut FunctionBuilder<'_>,
    ty: Type,
    value: i64,
    addr: Value,
    offset: usize,
) {
    let value = fb.ins().iconst(ty, value);
    store(fb, value, addr, offset);
}

/// Start the record at `addr` before a call: an empty header that names
/// the capacity of the payload.
pub(crate) fn init_outcome(fb: &mut FunctionBuilder<'_>, addr: Value, capacity: usize) {
    let zero = fb.ins().iconst(types::I64, 0);
    for offset in (0..OUTCOME_HEADER_SIZE).step_by(PTR_SIZE) {
        store(fb, zero, addr, offset);
    }
    let capacity = capacity as i64;
    store_const(fb, types::I32, capacity, addr, OUTCOME_PAYLOAD_SIZE_OFFSET);
}

/// The code and the environment of the closure at `addr`.
pub(crate) fn load_closure(fb: &mut FunctionBuilder<'_>, addr: Value) -> (Value, Value) {
    let function = load_ptr(fb, addr, 0);
    (function, load_ptr(fb, addr, CLOSURE_ENV_OFFSET))
}

pub(crate) fn store_closure(
    fb: &mut FunctionBuilder<'_>,
    addr: Value,
    function: Value,
    environment: Value,
) {
    store(fb, function, addr, 0);
    store(fb, environment, addr, CLOSURE_ENV_OFFSET);
}

/// The register type of an integer with this many bits.
pub(crate) const fn int_clif_ty(bits: u8) -> Type {
    match bits {
        8 => types::I8,
        16 => types::I16,
        32 => types::I32,
        _ => types::I64,
    }
}

/// The runtime functions that give up one owner. A value that can be part
/// of a cycle needs the second, which also considers it for collection.
pub(crate) const RELEASE: [&str; 2] = [symbols::RT_RC_DEC_ACYCLIC, symbols::RT_RC_DEC_CYCLIC];

/// The address of a field, which for the first is the address of the whole.
pub(crate) fn field_addr(fb: &mut FunctionBuilder<'_>, base: Value, offset: usize) -> Value {
    if offset == 0 {
        base
    } else {
        fb.ins().iadd_imm_s(base, offset as i64)
    }
}

/// A stack slot of this size, aligned to a power of two.
pub(crate) fn stack_slot(fb: &mut FunctionBuilder<'_>, size: usize, align: usize) -> StackSlot {
    fb.create_sized_stack_slot(StackSlotData::new(
        StackSlotKind::ExplicitSlot,
        size as u32,
        align.trailing_zeros() as u8,
    ))
}

/// Allocates an aligned temporary stack slot for `size` bytes / `align` alignment.
pub(crate) fn alloc_temp_slot(
    fb: &mut FunctionBuilder<'_>,
    size: usize,
    align: usize,
) -> (StackSlot, Value) {
    let slot = stack_slot(fb, size.max(1), align.max(1));
    let addr = fb.ins().stack_addr(PTR_CLIF_TYPE, slot, 0);
    (slot, addr)
}

/// Reserves a stack slot for a value that the runtime may also write as
/// whole words.
pub(crate) fn word_slot(fb: &mut FunctionBuilder<'_>, layout: &TypeLayout) -> Value {
    alloc_temp_slot(fb, layout.size.max(PTR_SIZE), layout.align.max(PTR_ALIGN)).1
}

/// Reserves a zeroed stack slot, so that padding and the unused part of
/// an enum are the same in every run.
pub(crate) fn zeroed_slot(fb: &mut FunctionBuilder<'_>, size: usize) -> Value {
    let size = align_up(size.max(PTR_SIZE), PTR_SIZE);
    let (_, addr) = alloc_temp_slot(fb, size, PTR_ALIGN);
    zero_words(fb, addr, size);
    addr
}

pub(crate) fn zero_words(fb: &mut FunctionBuilder<'_>, addr: Value, size: usize) {
    let zero = fb.ins().iconst(types::I64, 0);
    for offset in (0..size).step_by(PTR_SIZE) {
        store(fb, zero, addr, offset);
    }
}

/// Maximum byte count copied inline via unrolled load/store pairs before delegating to `memmove`.
const INLINE_MEMCPY_LIMIT: usize = 128;

/// Copies `size` bytes from `src` to `dst` using aligned 8/4/2/1-byte loads and stores
/// up to [`INLINE_MEMCPY_LIMIT`], and a `LibCall::Memmove` call for larger payloads.
pub(crate) fn emit_memcpy(
    fb: &mut FunctionBuilder<'_>,
    dst: Value,
    src: Value,
    size: usize,
    align: usize,
) {
    if size == 0 {
        return;
    }
    if size > INLINE_MEMCPY_LIMIT {
        let mut sig = Signature::new(fb.func.signature.call_conv);
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
        sig.returns.push(AbiParam::new(PTR_CLIF_TYPE));
        let sig = fb.import_signature(sig);
        let memmove = fb.import_function(ExtFuncData {
            name: ExternalName::LibCall(LibCall::Memmove),
            signature: sig,
            colocated: false,
            patchable: false,
        });
        let len = fb.ins().iconst(PTR_CLIF_TYPE, size as i64);
        fb.ins().call(memmove, &[dst, src, len]);
        return;
    }
    let flags = MemFlagsData::trusted();
    let mut offset = 0usize;
    let step_max = align.clamp(1, 8);
    while offset < size {
        let rem = size - offset;
        let (ty, step) = if rem >= 8 && step_max >= 8 {
            (types::I64, 8)
        } else if rem >= 4 && step_max >= 4 {
            (types::I32, 4)
        } else if rem >= 2 && step_max >= 2 {
            (types::I16, 2)
        } else {
            (types::I8, 1)
        };
        let v = fb.ins().load(ty, flags, src, offset as i32);
        fb.ins().store(flags, v, dst, offset as i32);
        offset += step;
    }
}

/// Complete the function `id`. The verifier checks it before Cranelift changes
/// it.
fn define<'a>(
    module: &mut CodeModule<'a>,
    id: FuncId,
    symbol: impl Display,
    ctx: Context,
    output: &mut ClifOutput<'_>,
    report: Report<'a>,
) -> Result<FuncId, CodegenError> {
    let symbol = symbol.to_string();
    output.keep(&symbol, &ctx);
    module.define(Body {
        id,
        symbol,
        ctx,
        stop: None,
        measured: false,
        report,
    })?;
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{OptLevel, host_target};
    use cranelift_codegen::ir::{AbiParam, InstBuilder, types};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::Linkage;

    #[test]
    fn verification_failure_keeps_the_body_when_dumps_are_off() {
        let module = &mut CodeModule::on_one_thread(host_target().unwrap(), OptLevel::None);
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

        let skip = &mut ClifOutput::Skip;
        let error = define(module, id, "broken", ctx, skip, Report::None)
            .and_then(|_| module.write_all())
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
