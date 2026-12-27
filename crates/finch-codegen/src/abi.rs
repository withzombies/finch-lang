//! Calling conventions, Cranelift signature construction, runtime import
//! prototypes, and process entry-point (`main`) emission.

use core::ops::Range;
use cranelift_codegen::ir::{AbiParam, InstBuilder, Signature, Value, types};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilder;
use cranelift_module::{FuncId as ClifFuncId, Linkage, Module};
use finch_abi::builtins::Scalar;
use finch_abi::{
    OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET, OUTCOME_SCOPE_ID_OFFSET,
    OUTCOME_STATUS_OFFSET, STACK_ALIGNMENT_BYTES, SupportedTarget,
};
use finch_mir::{MirFunction, MirModule, MirType};

use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{LayoutCache, PTR_CLIF_TYPE, PTR_SIZE, StorageRepr, TypeLayout, align_up};
use crate::lower::code_module::CodeModule;
use crate::lower::emit::{
    ClifOutput, build, build_local, call, load, signature, store, store_const,
};
use crate::lower::func::FuncLowering;

/// How a compiled [`MirFunction`] communicates return values, errors, and cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuncAbiMode {
    /// Direct leaf ABI (`!is_cancellable && error_ty.is_none()`):
    /// `(optional sret_ptr, params...) -> optional scalar_ret`.
    Direct,
    /// Three-exit cancellable/fallible ABI (`is_cancellable || error_ty.is_some()`):
    /// `(outcome_ptr: *mut OutcomeHeader, params...) -> status: u8`
    /// where `status` is [`CallStatus::Ok`] (`0`), [`CallStatus::Err`] (`1`), or
    /// [`CallStatus::Cancel`] (`2`) and the payload lives at `outcome_ptr + OUTCOME_HEADER_SIZE`.
    ThreeExit,
}

/// How the C process entry point (`main`) is generated for a compiled module.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EntryMode {
    /// Emit C `main(argc, argv) -> i32` calling `rt_runtime_main(argc, argv, __finch_entry_trampoline)`
    /// to boot the M:N green-thread runtime (`guide/src/getting-started.md#running-single-file-scripts-with-finchc`, `finch-rt`).
    #[default]
    RuntimeMain,
    /// Emit C `main(argc, argv) -> i32` calling `__finch_entry_trampoline()` directly
    /// (minimal freestanding mode without requiring the M:N scheduler).
    DirectMain,
    /// Do not emit a C `main` symbol (e.g. library object or helper module).
    Library,
}

/// Resolved ABI metadata for one [`MirFunction`].
#[derive(Debug, Clone)]
pub struct FuncAbi {
    /// Direct vs 3-exit calling convention.
    pub mode: FuncAbiMode,
    /// Cranelift signature for calling/defining this function.
    pub signature: Signature,
    /// Whether parameter 0 in the Cranelift signature is an implicit `sret` pointer (`Direct` mode only).
    pub has_sret: bool,
    /// Byte size of the `OutcomeHeader` payload area (`max(ret_size, err_size)` in `ThreeExit` mode).
    pub outcome_payload_size: usize,
    /// Total byte size of the `OutcomeHeader` + payload buffer (rounded up to 16 bytes).
    pub outcome_total_size: usize,
    /// Byte size of the normal return value.
    pub ret_size: usize,
    /// Byte size of the optional error value (`0` if `error_ty` is `None`).
    pub err_size: usize,
    /// For each MIR parameter index, the corresponding Cranelift parameter index
    /// (or `None` if zero-sized) and whether it is passed indirectly by pointer.
    pub param_map: Vec<Option<(usize, bool)>>,
}

/// Determines the ABI mode for a [`MirFunction`].
pub const fn func_abi_mode(func: &MirFunction) -> FuncAbiMode {
    call_mode(func.is_cancellable, func.error_ty.is_some())
}

pub(crate) const fn call_mode(cancellable: bool, fallible: bool) -> FuncAbiMode {
    if cancellable || fallible {
        FuncAbiMode::ThreeExit
    } else {
        FuncAbiMode::Direct
    }
}

/// The status selects one payload. All three exits share the same header.
/// Return (payload capacity, stride including header and any tail padding).
pub(crate) fn outcome_layout(ok_size: usize, err_size: usize) -> (usize, usize) {
    let capacity = ok_size.max(err_size);
    let stride = align_up(OUTCOME_HEADER_SIZE + capacity, OUTCOME_ALIGN);
    (capacity, stride)
}

/// The alignment of an outcome record, which a caller keeps in a stack slot.
pub(crate) const OUTCOME_ALIGN: usize = STACK_ALIGNMENT_BYTES;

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

/// What comes before the parameters: for a direct call the result, in a
/// register or through a pointer, and for three exits the outcome and the
/// status. Answers whether the first parameter is the pointer for a result.
fn leading_slots(sig: &mut Signature, mode: FuncAbiMode, ret: &TypeLayout) -> bool {
    match (mode, &ret.repr) {
        (FuncAbiMode::Direct, StorageRepr::ZeroSized) => false,
        (FuncAbiMode::Direct, StorageRepr::Scalar(ty)) => {
            sig.returns.push(AbiParam::new(*ty));
            false
        }
        (FuncAbiMode::Direct, StorageRepr::Memory { .. }) => {
            sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
            true
        }
        (FuncAbiMode::ThreeExit, _) => {
            // `outcome_ptr: *mut OutcomeHeader` and a `CallStatus`.
            sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
            sig.returns.push(AbiParam::new(types::I8));
            false
        }
    }
}

/// Copy a propagated exit between records at the same byte offsets.
/// The status and flags travel with the exit, as does the scope ID.
/// The capacity belongs to the caller, which may eventually free the
/// record using that size. Cancellation (`None`) carries no payload.
#[cfg_attr(kani, kani::requires(caller_capacity <= u32::MAX as usize))]
#[cfg_attr(kani, kani::ensures(|ranges| crate::kani_proofs::preserves_outcome_capacity(
    ranges, error_bytes, caller_capacity
)))]
pub(crate) fn forwarded_ranges(
    error_bytes: Option<usize>,
    caller_capacity: usize,
) -> [Range<usize>; 2] {
    let payload = error_bytes.unwrap_or(0).min(caller_capacity);
    [
        OUTCOME_STATUS_OFFSET..OUTCOME_PAYLOAD_SIZE_OFFSET,
        OUTCOME_SCOPE_ID_OFFSET..OUTCOME_HEADER_SIZE + payload,
    ]
}

/// Computes the complete [`FuncAbi`] for a [`MirFunction`].
pub fn compute_func_abi(
    module: &MirModule,
    func: &MirFunction,
    layouts: &mut LayoutCache,
    target: SupportedTarget,
) -> FuncAbi {
    let call_conv = default_call_conv(target);
    let mode = func_abi_mode(func);
    let ret_layout = layouts.type_layout(module, &func.return_ty);
    let err_layout = func
        .error_ty
        .as_ref()
        .map(|ty| layouts.type_layout(module, ty));

    let mut sig = Signature::new(call_conv);
    let has_sret = leading_slots(&mut sig, mode, &ret_layout);
    let (outcome_payload_size, outcome_total_size) = match mode {
        FuncAbiMode::Direct => (0, 0),
        FuncAbiMode::ThreeExit => {
            let err_sz = err_layout.as_ref().map_or(0, |l| l.size);
            outcome_layout(ret_layout.size, err_sz)
        }
    };

    let mut param_map = Vec::with_capacity(func.params.len());
    for &param_local in &func.params {
        let param_ty = &func.locals[param_local.index()].ty;
        let layout = layouts.type_layout(module, param_ty);
        let slot = layout.parameter();
        let indirect = matches!(layout.repr, StorageRepr::Memory { .. });
        param_map.push(slot.map(|_| (sig.params.len(), indirect)));
        sig.params.extend(slot.map(AbiParam::new));
    }

    FuncAbi {
        mode,
        signature: sig,
        has_sret,
        outcome_payload_size,
        outcome_total_size,
        ret_size: ret_layout.size,
        err_size: err_layout.map_or(0, |l| l.size),
        param_map,
    }
}

/// Computes a Cranelift [`Signature`] for an indirect `FnPtr` or `Closure` call.
pub fn compute_indirect_sig(
    module: &MirModule,
    param_tys: &[MirType],
    ret_ty: &MirType,
    has_env_ptr: bool,
    mode: FuncAbiMode,
    layouts: &mut LayoutCache,
    target: SupportedTarget,
) -> (Signature, bool) {
    let call_conv = default_call_conv(target);
    let ret_layout = layouts.type_layout(module, ret_ty);
    let mut sig = Signature::new(call_conv);
    let has_sret = leading_slots(&mut sig, mode, &ret_layout);

    if has_env_ptr {
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
    }

    for ty in param_tys {
        let slot = layouts.type_layout(module, ty).parameter();
        sig.params.extend(slot.map(AbiParam::new));
    }

    (sig, has_sret)
}

/// Match the C compiler's extension of narrow arguments on the way into
/// Rust. On Linux x64 a comparison can write only the low byte of a
/// register, while the callee uses the full 32 bits (for example, to pick
/// the length of "true" or "false"). Internal Finch calls use their own ABI.
pub(crate) fn c_parameter(ty: types::Type, signed: bool) -> AbiParam {
    let param = AbiParam::new(ty);
    match ty {
        types::I8 | types::I16 if signed => param.sext(),
        types::I8 | types::I16 => param.uext(),
        _ => param,
    }
}

/// The C signature of a runtime function, or `None` for one whose signature
/// follows from the call.
pub fn known_runtime_signature(name: &str, call_conv: CallConv) -> Option<Signature> {
    let lower = |slot: &Scalar| match slot {
        Scalar::I8 => types::I8,
        Scalar::I32 => types::I32,
        Scalar::I64 => types::I64,
        Scalar::F64 => types::F64,
        Scalar::Pointer => PTR_CLIF_TYPE,
    };
    let make = |params: &[Scalar], results: &[Scalar]| Signature {
        // The runtime uses narrow slots only for booleans and unsigned bytes.
        params: params
            .iter()
            .map(|slot| c_parameter(lower(slot), false))
            .collect(),
        returns: results
            .iter()
            .map(|slot| AbiParam::new(lower(slot)))
            .collect(),
        call_conv,
    };
    if let Some(builtin) = finch_abi::builtins::lookup_symbol(name) {
        let (params, results) = builtin.signature();
        return Some(make(&params, &results));
    }
    let (params, results) = finch_abi::lookup_runtime_symbol(name)?.signature?;
    Some(make(params, results))
}

/// How `main` starts the runtime.
#[derive(Clone, Copy)]
pub(crate) struct RuntimeStart {
    /// `rt_runtime_main`.
    pub main: ClifFuncId,
    /// See [`crate::CodegenOptions::hash_seed`].
    pub hash_seed: Option<u64>,
}

/// Emits the C process entry point `main(argc: i32, argv: *const *const u8) -> i32`
/// and internal `__finch_entry_trampoline() -> i32` calling `entry_func_id`.
/// The runtime function starts the scheduler. Without it, `main` calls the
/// trampoline itself.
pub(crate) fn emit_entry(
    object_module: &mut CodeModule<'_>,
    target: SupportedTarget,
    entry_func_id: ClifFuncId,
    entry_abi: &FuncAbi,
    entry_ret_ty: &MirType,
    runtime: Option<RuntimeStart>,
    output: &mut ClifOutput<'_>,
) -> Result<(), CodegenError> {
    let conv = default_call_conv(target);
    let sig = signature(conv, &[], &[types::I32]);
    let name = "__finch_entry_trampoline";
    let trampoline = build_local(object_module, name, sig, output, |module, fb, _| {
        let code = match entry_abi.mode {
            FuncAbiMode::Direct => {
                let buffer = entry_abi
                    .has_sret
                    .then(|| FuncLowering::alloc_temp_slot(fb, entry_abi.ret_size.max(8), 8).1);
                let args: Vec<_> = buffer.into_iter().collect();
                let inst = call(module, fb, entry_func_id, &args);
                // If entry returns Void (standard `func main()`), exit 0.
                // If entry returns an integer in a test fixture, return it as exit code.
                match entry_ret_ty {
                    MirType::Int { bits: 32, .. } => fb.inst_results(inst)[0],
                    MirType::Int { bits: 64, .. } => {
                        let code = fb.inst_results(inst)[0];
                        fb.ins().ireduce(types::I32, code)
                    }
                    _ => fb.ins().iconst(types::I32, 0),
                }
            }
            FuncAbiMode::ThreeExit => {
                let size = entry_abi.outcome_total_size.max(OUTCOME_HEADER_SIZE);
                let (_, outcome) = FuncLowering::alloc_temp_slot(fb, size, OUTCOME_ALIGN);
                init_outcome(fb, outcome, entry_abi.outcome_payload_size);
                let inst = call(module, fb, entry_func_id, &[outcome]);
                let status = fb.inst_results(inst)[0];
                let code = fb.ins().uextend(types::I32, status);
                if matches!(entry_ret_ty, MirType::Int { bits: 32 | 64, .. }) {
                    // After success, the integer is the exit code.
                    let (ok, other) = (fb.create_block(), fb.create_block());
                    fb.ins().brif(status, other, &[], ok, &[]);
                    fb.switch_to_block(ok);
                    let value = load(fb, types::I32, outcome, OUTCOME_HEADER_SIZE);
                    fb.ins().return_(&[value]);
                    fb.switch_to_block(other);
                }
                code
            }
        };
        fb.ins().return_(&[code]);
        Ok(())
    })?;

    let sig = signature(conv, &[types::I32, PTR_CLIF_TYPE], &[types::I32]);
    let id = object_module.declare_function("main", Linkage::Export, &sig)?;
    build(
        object_module,
        id,
        "main",
        sig,
        output,
        |module, fb, args| {
            let inst = match runtime {
                Some(start) => {
                    let entry = module.declare_func_in_func(trampoline, fb.func);
                    let entry = fb.ins().func_addr(PTR_CLIF_TYPE, entry);
                    let has_seed = fb
                        .ins()
                        .iconst(types::I8, i64::from(start.hash_seed.is_some()));
                    let seed = start.hash_seed.unwrap_or(0).cast_signed();
                    let seed = fb.ins().iconst(types::I64, seed);
                    let args = [args[0], args[1], entry, has_seed, seed];
                    call(module, fb, start.main, &args)
                }
                None => call(module, fb, trampoline, &[]),
            };
            let code = fb.inst_results(inst)[0];
            fb.ins().return_(&[code]);
            Ok(())
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use finch_abi::symbols;

    #[test]
    fn c_callers_extend_narrow_arguments_before_passing_them_to_rust() {
        for target in SupportedTarget::ALL {
            let conv = default_call_conv(target);
            for (symbol, index) in [
                (symbols::RT_STRING_FROM_BOOL, 0),
                (symbols::RT_PRINT_BOOL, 0),
                (symbols::RT_SCOPED_MASK_SET, 1),
                (symbols::RT_KEY_CALLBACK_SET, 0),
                ("rt_codec_enc_boolean", 1),
            ] {
                let sig = known_runtime_signature(symbol, conv).expect("known runtime import");
                assert_eq!(
                    sig.params[index],
                    AbiParam::new(types::I8).uext(),
                    "{symbol} on {target:?}"
                );
            }
        }
        for ty in [types::I8, types::I16] {
            assert_eq!(c_parameter(ty, true), AbiParam::new(ty).sext());
            assert_eq!(c_parameter(ty, false), AbiParam::new(ty).uext());
        }
        assert_eq!(c_parameter(types::I64, true), AbiParam::new(types::I64));
    }

    #[test]
    fn every_private_runtime_signature_matches_its_declaration() {
        for target in finch_abi::SupportedTarget::ALL {
            for decl in finch_abi::builtins::ALL {
                if decl.lowering != finch_abi::builtins::Lowering::Runtime {
                    continue;
                }
                let sig =
                    known_runtime_signature(decl.symbol, crate::isa::default_call_conv(target))
                        .unwrap_or_else(|| panic!("undeclared symbol {}", decl.symbol));
                let (params, results) = decl.signature();
                assert_eq!(sig.params.len(), params.len(), "{}", decl.symbol);
                assert_eq!(sig.returns.len(), results.len(), "{}", decl.symbol);
            }
        }
    }
}
