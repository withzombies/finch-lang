//! The entry point of a process: C `main` and the trampoline that calls the
//! Finch entry function.

use cranelift_codegen::ir::{InstBuilder, types};
use cranelift_module::{DataId, FuncId as ClifFuncId, Linkage, Module};
use finch_abi::{OUTCOME_HEADER_SIZE, SupportedTarget};
use finch_mir::MirType;

use super::code_module::CodeModule;
use crate::abi::{FuncAbi, FuncAbiMode, OUTCOME_ALIGN};
use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::PTR_CLIF_TYPE;
use crate::lower::emit::{
    ClifOutput, alloc_temp_slot, build, build_local, call, data_addr, init_outcome, load, signature,
};

/// The Finch function where the program begins.
#[derive(Clone, Copy)]
pub(crate) struct EntryFunction<'a> {
    pub id: ClifFuncId,
    pub abi: &'a FuncAbi,
    pub return_ty: &'a MirType,
}

/// How `main` starts the runtime.
#[derive(Clone, Copy)]
pub(crate) struct RuntimeStart {
    /// `rt_runtime_main`.
    pub main: ClifFuncId,
    /// See [`crate::CodegenOptions::hash_seed`].
    pub hash_seed: Option<u64>,
}

/// The packed files that the code uses, for the runtime.
#[derive(Clone, Copy)]
pub(crate) struct PackedList {
    /// `rt_packed_files`.
    pub start: ClifFuncId,
    /// The address of each table, in the order of the indexes in the code.
    pub list: DataId,
    pub count: usize,
}

/// Emits the C process entry point `main(argc: i32, argv: *const *const u8) -> i32`
/// and internal `__finch_entry_trampoline() -> i32` calling `entry`.
/// The runtime function starts the scheduler. Without it, `main` calls the
/// trampoline itself.
pub(crate) fn emit_entry(
    object_module: &mut CodeModule<'_>,
    target: SupportedTarget,
    entry: EntryFunction<'_>,
    packed: Option<PackedList>,
    runtime: Option<RuntimeStart>,
    output: &mut ClifOutput<'_>,
) -> Result<(), CodegenError> {
    let conv = default_call_conv(target);
    let sig = signature(conv, &[], &[types::I32]);
    let name = "__finch_entry_trampoline";
    let trampoline = build_local(object_module, name, sig, output, |module, fb, _| {
        let code = match entry.abi.mode {
            FuncAbiMode::Direct => {
                let buffer = entry
                    .abi
                    .has_sret
                    .then(|| alloc_temp_slot(fb, entry.abi.ret_size.max(8), 8).1);
                let args: Vec<_> = buffer.into_iter().collect();
                let inst = call(module, fb, entry.id, &args);
                // If entry returns Void (standard `func main()`), exit 0.
                // If entry returns an integer in a test fixture, return it as exit code.
                match entry.return_ty {
                    MirType::Int { bits: 32, .. } => fb.inst_results(inst)[0],
                    MirType::Int { bits: 64, .. } => {
                        let code = fb.inst_results(inst)[0];
                        fb.ins().ireduce(types::I32, code)
                    }
                    _ => fb.ins().iconst(types::I32, 0),
                }
            }
            FuncAbiMode::ThreeExit => {
                let size = entry.abi.outcome_total_size.max(OUTCOME_HEADER_SIZE);
                let (_, outcome) = alloc_temp_slot(fb, size, OUTCOME_ALIGN);
                init_outcome(fb, outcome, entry.abi.outcome_payload_size);
                let inst = call(module, fb, entry.id, &[outcome]);
                let status = fb.inst_results(inst)[0];
                let code = fb.ins().uextend(types::I32, status);
                if matches!(entry.return_ty, MirType::Int { bits: 32 | 64, .. }) {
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
            if let Some(packed) = packed {
                let list = data_addr(module, fb, packed.list);
                let count = fb.ins().iconst(types::I64, packed.count as i64);
                call(module, fb, packed.start, &[list, count]);
            }
            let inst = match runtime {
                Some(start) => {
                    let start_at = module.declare_func_in_func(trampoline, fb.func);
                    let start_at = fb.ins().func_addr(PTR_CLIF_TYPE, start_at);
                    let has_seed = fb
                        .ins()
                        .iconst(types::I8, i64::from(start.hash_seed.is_some()));
                    let seed = start.hash_seed.unwrap_or(0).cast_signed();
                    let seed = fb.ins().iconst(types::I64, seed);
                    let args = [args[0], args[1], start_at, has_seed, seed];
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
