//! Calling conventions, Cranelift signature construction, runtime import
//! prototypes, and process entry-point (`main`) emission.

use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, Signature, types};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{FuncId as ClifFuncId, Linkage, Module};
use cranelift_object::ObjectModule;
use finch_abi::{CallStatus, OUTCOME_HEADER_SIZE, SupportedTarget, symbols};
use finch_mir::{MirFunction, MirModule, MirType};

use crate::error::CodegenError;
use crate::isa::default_call_conv;
use crate::layout::{LayoutCache, PTR_CLIF_TYPE, StorageRepr, align_up};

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

/// How callers allocate `OutcomeHeader` records when calling [`FuncAbiMode::ThreeExit`] functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutcomeAllocation {
    /// Caller allocates a 16-byte-aligned stack slot (valid on fixed guarded stacks, zero heap overhead).
    #[default]
    StackSlot,
    /// Caller allocates via `rt_outcome_new(payload_size)` and frees via `rt_outcome_free(outcome)`
    /// (historical design archive: `book/cranelift.md#a-later-call-with-three-exits`).
    Heap,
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
    if func.is_cancellable || func.error_ty.is_some() {
        FuncAbiMode::ThreeExit
    } else {
        FuncAbiMode::Direct
    }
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
    let mut has_sret = false;
    let mut next_clif_param = 0usize;

    let (outcome_payload_size, outcome_total_size) = match mode {
        FuncAbiMode::Direct => {
            match ret_layout.repr {
                StorageRepr::ZeroSized => {}
                StorageRepr::Scalar(ty) => {
                    sig.returns.push(AbiParam::new(ty));
                }
                StorageRepr::Memory { .. } => {
                    has_sret = true;
                    sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
                    next_clif_param += 1;
                }
            }
            (0, 0)
        }
        FuncAbiMode::ThreeExit => {
            // Parameter 0 is always `outcome_ptr: *mut OutcomeHeader`.
            sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
            next_clif_param += 1;
            // Returns `CallStatus` (`u8` -> `I8`).
            sig.returns.push(AbiParam::new(types::I8));
            let err_sz = err_layout.as_ref().map_or(0, |l| l.size);
            let payload_sz = ret_layout.size.max(err_sz);
            let total_sz = align_up(OUTCOME_HEADER_SIZE + payload_sz, 16);
            (payload_sz, total_sz)
        }
    };

    let mut param_map = Vec::with_capacity(func.params.len());
    for &param_local in &func.params {
        let param_ty = &func.locals[param_local.index()].ty;
        let pl = layouts.type_layout(module, param_ty);
        match pl.repr {
            StorageRepr::ZeroSized => {
                param_map.push(None);
            }
            StorageRepr::Scalar(clif_ty) => {
                sig.params.push(AbiParam::new(clif_ty));
                param_map.push(Some((next_clif_param, false)));
                next_clif_param += 1;
            }
            StorageRepr::Memory { .. } => {
                sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
                param_map.push(Some((next_clif_param, true)));
                next_clif_param += 1;
            }
        }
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
    let mut has_sret = false;

    match mode {
        FuncAbiMode::Direct => match ret_layout.repr {
            StorageRepr::ZeroSized => {}
            StorageRepr::Scalar(ty) => sig.returns.push(AbiParam::new(ty)),
            StorageRepr::Memory { .. } => {
                has_sret = true;
                sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
            }
        },
        FuncAbiMode::ThreeExit => {
            sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
            sig.returns.push(AbiParam::new(types::I8));
        }
    }

    if has_env_ptr {
        sig.params.push(AbiParam::new(PTR_CLIF_TYPE));
    }

    for pty in param_tys {
        let pl = layouts.type_layout(module, pty);
        match pl.repr {
            StorageRepr::ZeroSized => {}
            StorageRepr::Scalar(ty) => sig.params.push(AbiParam::new(ty)),
            StorageRepr::Memory { .. } => sig.params.push(AbiParam::new(PTR_CLIF_TYPE)),
        }
    }

    (sig, has_sret)
}

/// Returns the canonical C ABI [`Signature`] for well-known `finch-rt` runtime
/// helper symbols (`finch_abi::symbols`), or `None` if the symbol is not in the
/// built-in table (in which case callers synthesize a C signature from the MIR call site).
pub fn known_runtime_signature(name: &str, call_conv: CallConv) -> Option<Signature> {
    let make = |params: &[types::Type], rets: &[types::Type]| {
        let mut sig = Signature::new(call_conv);
        for &p in params {
            sig.params.push(AbiParam::new(p));
        }
        for &r in rets {
            sig.returns.push(AbiParam::new(r));
        }
        sig
    };

    Some(match name {
        // Core / Printing
        symbols::RT_PRINT_I64 | symbols::RT_PRINT_U64 => make(&[types::I64], &[]),
        symbols::RT_PRINT_F64 => make(&[types::F64], &[]),
        symbols::RT_PRINT_STR => make(&[PTR_CLIF_TYPE], &[]),
        symbols::RT_PRINT_BOOL => make(&[types::I8], &[]),
        symbols::RT_ASSERT_FAIL | symbols::RT_PRECONDITION_FAIL => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                PTR_CLIF_TYPE,
                types::I64,
                types::I32,
            ],
            &[],
        ),

        // Memory / ARC / Weak / Cycles / Outcomes
        symbols::RT_ALLOC_OBJ => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_DEALLOC_OBJ
        | symbols::RT_RC_INC
        | symbols::RT_RC_DEC
        | symbols::RT_RC_DEC_ACYCLIC
        | symbols::RT_RC_DEC_CYCLIC
        | symbols::RT_MAKE_SHARED
        | symbols::RT_MAKE_SHARED_LEAVES => make(&[PTR_CLIF_TYPE], &[]),
        symbols::RT_RC_IS_UNIQUE => make(&[PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_FLUSH_SUSPECTS | symbols::RT_COLLECT_CYCLES => {
            make(&[PTR_CLIF_TYPE], &[types::I64])
        }
        symbols::RT_WEAK_STORE => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[]),
        symbols::RT_WEAK_LOAD => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_WEAK_CLEAR | symbols::RT_WEAK_DESTROY => make(&[PTR_CLIF_TYPE], &[]),
        symbols::RT_OUTCOME_NEW => make(&[types::I32], &[PTR_CLIF_TYPE]),
        symbols::RT_OUTCOME_FREE => make(&[PTR_CLIF_TYPE], &[]),

        // Scheduler / Tasks / Cancellation
        symbols::RT_RUNTIME_MAIN => {
            make(&[types::I32, PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I32])
        }
        symbols::RT_POLL_CHECK | symbols::RT_YIELD_NOW | symbols::RT_CANCEL_IS_REQUESTED => {
            make(&[PTR_CLIF_TYPE], &[types::I8])
        }
        symbols::RT_SLEEP_MS => make(&[PTR_CLIF_TYPE, types::I64], &[types::I8]),
        symbols::RT_SCOPED_MASK_SET => make(&[PTR_CLIF_TYPE, types::I8], &[types::I8]),

        // Strings
        symbols::RT_STRING_FROM_UTF8 => {
            make(&[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE], &[types::I8])
        }
        symbols::RT_STRING_BYTE_LEN | symbols::RT_STRING_CLUSTER_COUNT => {
            make(&[PTR_CLIF_TYPE], &[types::I64])
        }
        "rt_string_scalar_count" => make(&[PTR_CLIF_TYPE], &[types::I64]),
        symbols::RT_STRING_BYTES_PTR => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_STRING_CONCAT => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_STRING_EQ => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_STRING_CMP => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I32]),
        symbols::RT_STRING_HASH => make(&[PTR_CLIF_TYPE, types::I64, types::I64], &[types::I64]),
        symbols::RT_STRING_PREFIX | symbols::RT_STRING_SUFFIX => {
            make(&[PTR_CLIF_TYPE, types::I64], &[PTR_CLIF_TYPE])
        }
        symbols::RT_STRING_SLICE_UTF8 => make(
            &[PTR_CLIF_TYPE, types::I64, types::I64, PTR_CLIF_TYPE],
            &[types::I8],
        ),
        symbols::RT_STRING_FROM_UTF8_ARRAY => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_STRING_FROM_UTF8_LOSSY_ARRAY => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_STRING_NORMALIZE => make(&[PTR_CLIF_TYPE, types::I8], &[PTR_CLIF_TYPE]),
        symbols::RT_STRING_FROM_I64 => make(&[types::I64], &[PTR_CLIF_TYPE]),
        symbols::RT_STRING_FROM_BOOL => make(&[types::I8], &[PTR_CLIF_TYPE]),
        "rt_string_has_prefix" | "rt_string_has_suffix" | "rt_string_contains" => {
            make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8])
        }
        "rt_string_byte_offset_of" => {
            make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8])
        }
        "rt_string_trimmed"
        | "rt_string_lowercased"
        | "rt_string_uppercased"
        | "rt_string_lines"
        | "rt_string_utf8_to_array"
        | "rt_string_scalars_to_array" => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_string_replacing" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        "rt_string_drop_first" | "rt_string_drop_last" | "rt_string_repeating" => {
            make(&[PTR_CLIF_TYPE, types::I64], &[PTR_CLIF_TYPE])
        }
        "rt_string_split" | "rt_array_join_strings" => {
            make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE])
        }

        // Arrays
        symbols::RT_ARRAY_NEW => make(&[types::I64, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_ARRAY_LEN => make(&[PTR_CLIF_TYPE], &[types::I64]),
        symbols::RT_ARRAY_GET => make(&[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE], &[]),
        symbols::RT_ARRAY_SET => make(
            &[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_ARRAY_PUSH => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_ARRAY_SLICE => make(&[PTR_CLIF_TYPE, types::I64, types::I64], &[PTR_CLIF_TYPE]),
        "rt_array_data_ptr" => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),

        // Dictionaries
        symbols::RT_DICT_NEW => make(&[types::I64, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_DICT_LEN => make(&[PTR_CLIF_TYPE], &[types::I64]),
        symbols::RT_DICT_GET => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_DICT_INSERT => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_DICT_REMOVE => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_dict_contains_key" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        "rt_dict_keys_array" | "rt_dict_values_array" => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_dict_merge" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),

        // Sets
        symbols::RT_SET_NEW => make(&[types::I64, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_SET_LEN => make(&[PTR_CLIF_TYPE], &[types::I64]),
        symbols::RT_SET_CONTAINS => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_SET_INSERT => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_SET_REMOVE => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_set_to_array" => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_set_union"
        | "rt_set_intersection"
        | "rt_set_subtracting"
        | "rt_set_symmetric_difference" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_set_is_subset" | "rt_set_is_disjoint" => {
            make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8])
        }

        // Sync & Scopes
        symbols::RT_ATOMIC_NEW => make(&[types::I64], &[PTR_CLIF_TYPE]),
        symbols::RT_ATOMIC_READ => make(&[PTR_CLIF_TYPE], &[types::I64]),
        symbols::RT_ATOMIC_STORE => make(&[PTR_CLIF_TYPE, types::I64], &[]),
        symbols::RT_ATOMIC_ADD | symbols::RT_ATOMIC_FETCH_ADD => {
            make(&[PTR_CLIF_TYPE, types::I64], &[types::I64])
        }
        symbols::RT_MUTEX_NEW => make(&[], &[PTR_CLIF_TYPE]),
        symbols::RT_MUTEX_LOCK => make(&[PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_MUTEX_UNLOCK => make(&[PTR_CLIF_TYPE], &[]),
        symbols::RT_MUTEX_LOCK_MULTI => make(&[PTR_CLIF_TYPE, types::I64], &[types::I8]),
        symbols::RT_MUTEX_UNLOCK_MULTI => make(&[PTR_CLIF_TYPE, types::I64], &[]),
        symbols::RT_SEMAPHORE_NEW => make(&[types::I64], &[PTR_CLIF_TYPE]),
        symbols::RT_SEMAPHORE_ACQUIRE => make(&[PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_SEMAPHORE_TRY_ACQUIRE => make(&[PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_SEMAPHORE_RELEASE => make(&[PTR_CLIF_TYPE], &[]),
        symbols::RT_SERVICE_NEW => make(&[types::I64], &[PTR_CLIF_TYPE]),
        "rt_service_serve_closure" => make(
            &[
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I64,
                types::I64,
                types::I8,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I64,
            ],
            &[types::I8],
        ),
        "rt_service_call_closure" => make(
            &[
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I8,
                PTR_CLIF_TYPE,
                types::I64,
                PTR_CLIF_TYPE,
            ],
            &[types::I8],
        ),
        symbols::RT_SCOPE_BEGIN => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_SCOPE_CANCEL | symbols::RT_SCOPE_END => make(&[PTR_CLIF_TYPE], &[]),
        symbols::RT_SCOPE_SIGNAL_ERR => make(&[PTR_CLIF_TYPE, types::I64, types::I64], &[]),
        symbols::RT_SCOPE_DRAIN => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        "rt_alloc_raw" => make(&[types::I64], &[PTR_CLIF_TYPE]),
        "rt_free_raw" => make(&[PTR_CLIF_TYPE, types::I64], &[]),
        "rt_scope_spawn_closure_void" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        "rt_par_spawn_raw" => make(
            &[
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I8,
            ],
            &[PTR_CLIF_TYPE],
        ),
        "rt_par_join_raw" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        "rt_timeout_call_three_exit" => make(
            &[
                types::I64,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[types::I8],
        ),

        // TBB-inspired parallel engine (`finch-rt/src/stream/*`, `scope/{pool,race,cancellation}.rs`, `collections/array_par.rs`)
        symbols::RT_POOL_NEW => make(&[types::I64], &[PTR_CLIF_TYPE]),
        symbols::RT_POOL_LIMIT => make(&[PTR_CLIF_TYPE], &[types::I64]),
        symbols::RT_POOL_CURRENT | symbols::RT_POOL_TRY_ACQUIRE_SIBLING => {
            make(&[], &[PTR_CLIF_TYPE])
        }
        symbols::RT_POOL_PUSH_AMBIENT => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_POOL_POP_AMBIENT
        | symbols::RT_POOL_SIBLING_ENTER
        | symbols::RT_POOL_RELEASE_SIBLING
        | symbols::RT_STREAM_CURSOR_CLOSE
        | symbols::RT_FEEDER_CLOSE
        | symbols::RT_CANCELLATION_CANCEL => make(&[PTR_CLIF_TYPE], &[]),
        symbols::RT_POOL_SHOULD_SPAWN_SIBLING | symbols::RT_CANCELLATION_IS_CANCELLED => {
            make(&[PTR_CLIF_TYPE], &[types::I8])
        }
        symbols::RT_CANCELLATION_NEW | symbols::RT_STREAM_EMPTY => make(&[], &[PTR_CLIF_TYPE]),
        symbols::RT_TASKS_WITH_CANCELLATION_RUN => {
            make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8])
        }
        symbols::RT_TASKS_PAR_RACE => make(
            &[
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[types::I8],
        ),
        symbols::RT_STREAM_OPEN_CURSOR
        | symbols::RT_STREAM_FROM_ARRAY
        | symbols::RT_STREAM_LATEST
        | symbols::RT_STREAM_MERGE_ARRAY => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        symbols::RT_STREAM_CURSOR_NEXT => {
            make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8])
        }
        symbols::RT_STREAM_FROM_SET
        | symbols::RT_STREAM_CHAIN
        | symbols::RT_STREAM_MERGE_TWO
        | symbols::RT_LISTENER_CONNECTIONS_STREAM => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_STREAM_FROM_RANGE => {
            make(&[types::I64, types::I64, types::I8], &[PTR_CLIF_TYPE])
        }
        symbols::RT_STREAM_MAP => make(
            &[
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_STREAM_FILTER => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_STREAM_ZIP => make(
            &[
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I64,
            ],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_STREAM_BATCHED => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                types::I64,
                PTR_CLIF_TYPE,
                types::I8,
            ],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_STREAM_BUFFER => make(
            &[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_STREAM_PAR_MAP => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                types::I64,
                types::I8,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_STREAM_TO_ARRAY => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, types::I8, PTR_CLIF_TYPE],
            &[types::I8],
        ),
        symbols::RT_STREAM_PAR_EACH | symbols::RT_ARRAY_PAR_EACH => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[types::I8],
        ),
        symbols::RT_STREAM_PAR_REDUCE | symbols::RT_ARRAY_PAR_REDUCE => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[types::I8],
        ),
        symbols::RT_STREAM_WORKLIST => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                types::I64,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[PTR_CLIF_TYPE],
        ),
        symbols::RT_FEEDER_PUSH => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I8]),
        symbols::RT_FEEDER_PUSH_ALL => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[]),
        symbols::RT_ARRAY_PAR_MAP => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                types::I8,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I8,
                PTR_CLIF_TYPE,
            ],
            &[types::I8],
        ),

        // FFI bridge
        symbols::RT_FFI_CALL => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I32]),
        symbols::RT_BUFFER_BORROW_PIN | symbols::RT_BUFFER_BORROW_UNPIN => {
            make(&[PTR_CLIF_TYPE], &[])
        }

        // High-level Finch I/O wrappers (`finch-rt/src/io/finch_io.rs`)
        "rt_finch_listener_bind"
        | "rt_finch_listener_accept"
        | "rt_finch_socket_connect"
        | "rt_finch_socket_read_byte"
        | "rt_finch_socket_read_line"
        | "rt_finch_file_open"
        | "rt_finch_file_read_line"
        | "rt_finch_file_read_all"
        | "rt_finch_file_reader"
        | "rt_finch_reader_read_line" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[types::I32],
        ),
        "rt_finch_socket_read" | "rt_finch_reader_read_bytes" => make(
            &[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[types::I32],
        ),
        "rt_finch_socket_write_all"
        | "rt_finch_socket_write_bytes"
        | "rt_finch_file_write_all"
        | "rt_finch_file_write_bytes" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[types::I32],
        ),
        "rt_finch_listener_local_port" => make(&[PTR_CLIF_TYPE], &[types::I64]),
        "rt_finch_listener_close" | "rt_finch_socket_close" | "rt_finch_file_close" => {
            make(&[PTR_CLIF_TYPE], &[])
        }

        // Runtime Json & Tiny codecs (`finch-rt/src/codec.rs`)
        "rt_codec_json_quote" | "rt_codec_enc_finish" => make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_codec_enc_new" => make(&[types::I8], &[PTR_CLIF_TYPE]),
        "rt_codec_enc_field_end"
        | "rt_codec_enc_list_elem"
        | "rt_codec_enc_free"
        | "rt_codec_dec_free" => make(&[PTR_CLIF_TYPE], &[]),
        "rt_codec_dec_is_null" => make(&[PTR_CLIF_TYPE], &[types::I8]),
        "rt_codec_rec_field_decoder" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_codec_dec_list_elem" | "rt_codec_dec_map_key" | "rt_codec_dec_map_val" => {
            make(&[PTR_CLIF_TYPE, types::I64], &[PTR_CLIF_TYPE])
        }
        "rt_codec_enc_begin_record" | "rt_codec_enc_field_key" | "rt_codec_enc_string" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[types::I32],
        ),
        "rt_codec_enc_end_record"
        | "rt_codec_enc_begin_list"
        | "rt_codec_enc_end_list"
        | "rt_codec_enc_null"
        | "rt_codec_dec_check_unknown" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I32]),
        "rt_codec_enc_integer" => make(&[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE], &[types::I32]),
        "rt_codec_enc_float" => make(&[PTR_CLIF_TYPE, types::F64, PTR_CLIF_TYPE], &[types::I32]),
        "rt_codec_enc_boolean" => make(&[PTR_CLIF_TYPE, types::I8, PTR_CLIF_TYPE], &[types::I32]),
        "rt_codec_parse_json"
        | "rt_codec_parse_tiny"
        | "rt_codec_dec_integer"
        | "rt_codec_dec_float"
        | "rt_codec_dec_string"
        | "rt_codec_dec_boolean"
        | "rt_codec_dec_list_len"
        | "rt_codec_dec_map_len" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[types::I32],
        ),
        "rt_codec_dec_record" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[types::I32],
        ),

        // Batteries-included stdlib runtime intrinsics (`rt_batt_*`)
        "rt_batt_datetime_now_utc" => make(&[], &[PTR_CLIF_TYPE]),
        "rt_batt_crypto_random_bytes" | "rt_batt_sqlite_close" => {
            make(&[types::I64], &[PTR_CLIF_TYPE])
        }
        "rt_batt_crypto_ed25519_pubkey" | "rt_batt_crypto_x25519_pubkey" => {
            make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE])
        }
        "rt_batt_hash_digest" | "rt_batt_datetime_tz_info" => {
            make(&[types::I64, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE])
        }
        "rt_batt_regex_validate" | "rt_batt_watch_poll" | "rt_batt_sqlite_open" => {
            make(&[PTR_CLIF_TYPE, types::I64], &[PTR_CLIF_TYPE])
        }
        "rt_batt_crypto_ed25519_sign" | "rt_batt_crypto_x25519_dh" => {
            make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE])
        }
        "rt_batt_crypto_argon2id_verify" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I64]),
        "rt_batt_hash_hmac" | "rt_batt_sqlite_query" => make(
            &[types::I64, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_compress" | "rt_batt_decompress" => {
            make(&[types::I64, types::I64, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE])
        }
        "rt_batt_regex_is_match" => {
            make(&[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE], &[types::I64])
        }
        "rt_batt_regex_captures" => make(
            &[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_crypto_ed25519_verify" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[types::I64],
        ),
        "rt_batt_http_exchange" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_crypto_hkdf_sha256" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE, types::I64],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_regex_find_all" | "rt_batt_regex_split" => make(
            &[PTR_CLIF_TYPE, types::I64, PTR_CLIF_TYPE, types::I64],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_crypto_aead_seal" | "rt_batt_crypto_aead_open" => make(
            &[
                types::I64,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
            ],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_crypto_argon2id_hash" => make(
            &[
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I64,
                types::I64,
                types::I64,
            ],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_regex_replace" => make(
            &[
                PTR_CLIF_TYPE,
                types::I64,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I64,
            ],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_fs_op" | "rt_batt_bignum_op" => make(
            &[
                types::I64,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                PTR_CLIF_TYPE,
                types::I64,
            ],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_bignum_str_op" => make(
            &[types::I64, PTR_CLIF_TYPE, PTR_CLIF_TYPE, types::I64],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_math_unary" => make(&[types::I64, types::F64], &[types::F64]),
        "rt_batt_math_binary" => make(&[types::I64, types::F64, types::F64], &[types::F64]),
        "rt_batt_mem_ct_eq" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[types::I64]),
        "rt_batt_mem_wipe_handle" => make(&[PTR_CLIF_TYPE], &[types::I64]),
        "rt_batt_tls_client_new" => make(&[PTR_CLIF_TYPE, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_batt_tls_server_new" => make(
            &[PTR_CLIF_TYPE, PTR_CLIF_TYPE, PTR_CLIF_TYPE],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_tls_io" => make(&[types::I64, types::I64, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),
        "rt_batt_tls_free" => make(&[types::I64], &[PTR_CLIF_TYPE]),
        "rt_batt_tls_self_signed_cert" | "rt_batt_process_run" | "rt_batt_process_spawn" => {
            make(&[PTR_CLIF_TYPE], &[PTR_CLIF_TYPE])
        }
        "rt_batt_process_child_io" => make(
            &[types::I64, types::I64, PTR_CLIF_TYPE, types::I64],
            &[PTR_CLIF_TYPE],
        ),
        "rt_batt_process_env_op" => make(&[types::I64, PTR_CLIF_TYPE], &[PTR_CLIF_TYPE]),

        _ => return None,
    })
}

/// Emits the C process entry point `main(argc: i32, argv: *const *const u8) -> i32`
/// and internal `__finch_entry_trampoline() -> i32` calling `entry_func_id`.
///
/// Returns `(trampoline_clif, main_clif)` IR strings for snapshot dumping when requested.
#[allow(clippy::too_many_arguments)]
pub fn emit_c_entry_point(
    object_module: &mut ObjectModule,
    target: SupportedTarget,
    entry_mode: EntryMode,
    entry_func_id: ClifFuncId,
    entry_abi: &FuncAbi,
    entry_ret_ty: &MirType,
    rt_runtime_main_id: Option<ClifFuncId>,
) -> Result<Vec<(String, String)>, CodegenError> {
    if entry_mode == EntryMode::Library {
        return Ok(Vec::new());
    }

    let call_conv = default_call_conv(target);
    let mut clif_dumps = Vec::new();

    // 1. Emit internal `__finch_entry_trampoline() -> i32`.
    let mut tramp_sig = Signature::new(call_conv);
    tramp_sig.returns.push(AbiParam::new(types::I32));

    let tramp_id = object_module
        .declare_function("__finch_entry_trampoline", Linkage::Local, &tramp_sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = tramp_sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.switch_to_block(entry_bb);
        fb.seal_block(entry_bb);

        let callee_ref = object_module.declare_func_in_func(entry_func_id, fb.func);

        let exit_code = match entry_abi.mode {
            FuncAbiMode::Direct => {
                let mut call_args = Vec::new();
                if entry_abi.has_sret {
                    let sret_slot =
                        fb.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                            cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                            entry_abi.ret_size.max(8) as u32,
                            3,
                        ));
                    let sret_addr = fb.ins().stack_addr(PTR_CLIF_TYPE, sret_slot, 0);
                    call_args.push(sret_addr);
                }
                let call_inst = fb.ins().call(callee_ref, &call_args);
                // If entry returns Void (standard `func main()`), exit 0.
                // If entry returns an integer in a test fixture, return it as exit code.
                match entry_ret_ty {
                    MirType::Int { bits: 32, .. } => fb.inst_results(call_inst)[0],
                    MirType::Int { bits: 64, .. } => {
                        let res = fb.inst_results(call_inst)[0];
                        fb.ins().ireduce(types::I32, res)
                    }
                    _ => fb.ins().iconst(types::I32, 0),
                }
            }
            FuncAbiMode::ThreeExit => {
                let outcome_slot =
                    fb.create_sized_stack_slot(cranelift_codegen::ir::StackSlotData::new(
                        cranelift_codegen::ir::StackSlotKind::ExplicitSlot,
                        entry_abi.outcome_total_size.max(OUTCOME_HEADER_SIZE) as u32,
                        4,
                    ));
                let outcome_addr = fb.ins().stack_addr(PTR_CLIF_TYPE, outcome_slot, 0);
                // Zero-initialize the 16-byte OutcomeHeader.
                let zero64 = fb.ins().iconst(types::I64, 0);
                fb.ins()
                    .store(MemFlagsData::trusted(), zero64, outcome_addr, 0);
                fb.ins()
                    .store(MemFlagsData::trusted(), zero64, outcome_addr, 8);

                let call_inst = fb.ins().call(callee_ref, &[outcome_addr]);
                let status = fb.inst_results(call_inst)[0];

                // Status 0 -> 0 (or integer payload if entry returns Int), 1 -> 1, 2 -> 2.
                let bb_ok = fb.create_block();
                let bb_non_ok = fb.create_block();
                let is_ok = fb.ins().icmp_imm_s(
                    cranelift_codegen::ir::condcodes::IntCC::Equal,
                    status,
                    CallStatus::Ok.as_u8() as i64,
                );
                fb.ins().brif(is_ok, bb_ok, &[], bb_non_ok, &[]);

                fb.switch_to_block(bb_ok);
                let ok_code = match entry_ret_ty {
                    MirType::Int { bits: 32, .. } => fb.ins().load(
                        types::I32,
                        MemFlagsData::trusted(),
                        outcome_addr,
                        OUTCOME_HEADER_SIZE as i32,
                    ),
                    MirType::Int { bits: 64, .. } => {
                        let v = fb.ins().load(
                            types::I64,
                            MemFlagsData::trusted(),
                            outcome_addr,
                            OUTCOME_HEADER_SIZE as i32,
                        );
                        fb.ins().ireduce(types::I32, v)
                    }
                    _ => fb.ins().iconst(types::I32, 0),
                };
                fb.ins().return_(&[ok_code]);

                fb.switch_to_block(bb_non_ok);
                let err_code = fb.ins().uextend(types::I32, status);
                fb.ins().return_(&[err_code]);

                fb.seal_all_blocks();
                fb.finalize(object_module.target_config());
                // Early return path handled all returns above.
                let tramp_ir = ctx.func.display().to_string();
                cranelift_codegen::verify_function(&ctx.func, object_module.isa()).map_err(
                    |e| CodegenError::ClifVerify {
                        symbol: "__finch_entry_trampoline".to_owned(),
                        details: e.to_string(),
                        clif: tramp_ir.clone(),
                    },
                )?;
                clif_dumps.push(("__finch_entry_trampoline".to_owned(), tramp_ir));
                object_module
                    .define_function(tramp_id, &mut ctx)
                    .map_err(|e| CodegenError::Module(e.to_string()))?;
                object_module.clear_context(&mut ctx);

                return emit_c_main_wrapper(
                    object_module,
                    call_conv,
                    entry_mode,
                    tramp_id,
                    rt_runtime_main_id,
                    clif_dumps,
                );
            }
        };

        fb.ins().return_(&[exit_code]);
        fb.seal_all_blocks();
        fb.finalize(object_module.target_config());
    }

    let tramp_ir = ctx.func.display().to_string();
    cranelift_codegen::verify_function(&ctx.func, object_module.isa()).map_err(|e| {
        CodegenError::ClifVerify {
            symbol: "__finch_entry_trampoline".to_owned(),
            details: e.to_string(),
            clif: tramp_ir.clone(),
        }
    })?;
    clif_dumps.push(("__finch_entry_trampoline".to_owned(), tramp_ir));
    object_module
        .define_function(tramp_id, &mut ctx)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    object_module.clear_context(&mut ctx);

    emit_c_main_wrapper(
        object_module,
        call_conv,
        entry_mode,
        tramp_id,
        rt_runtime_main_id,
        clif_dumps,
    )
}

fn emit_c_main_wrapper(
    object_module: &mut ObjectModule,
    call_conv: CallConv,
    entry_mode: EntryMode,
    tramp_id: ClifFuncId,
    rt_runtime_main_id: Option<ClifFuncId>,
    mut clif_dumps: Vec<(String, String)>,
) -> Result<Vec<(String, String)>, CodegenError> {
    let mut main_sig = Signature::new(call_conv);
    main_sig.params.push(AbiParam::new(types::I32)); // argc
    main_sig.params.push(AbiParam::new(PTR_CLIF_TYPE)); // argv
    main_sig.returns.push(AbiParam::new(types::I32)); // exit status

    let main_id = object_module
        .declare_function("main", Linkage::Export, &main_sig)
        .map_err(|e| CodegenError::Module(e.to_string()))?;

    let mut ctx = object_module.make_context();
    ctx.func.signature = main_sig;
    let mut fb_ctx = FunctionBuilderContext::new();
    {
        let mut fb = FunctionBuilder::new(&mut ctx.func, &mut fb_ctx);
        let entry_bb = fb.create_block();
        fb.append_block_params_for_function_params(entry_bb);
        fb.switch_to_block(entry_bb);
        fb.seal_block(entry_bb);

        let argc = fb.block_params(entry_bb)[0];
        let argv = fb.block_params(entry_bb)[1];

        let exit_code = match entry_mode {
            EntryMode::RuntimeMain => {
                let rt_main_id = rt_runtime_main_id.ok_or_else(|| {
                    CodegenError::Module(
                        "EntryMode::RuntimeMain requires `rt_runtime_main` to be declared"
                            .to_owned(),
                    )
                })?;
                let rt_main_ref = object_module.declare_func_in_func(rt_main_id, fb.func);
                let tramp_ref = object_module.declare_func_in_func(tramp_id, fb.func);
                let tramp_addr = fb.ins().func_addr(PTR_CLIF_TYPE, tramp_ref);
                let call = fb.ins().call(rt_main_ref, &[argc, argv, tramp_addr]);
                fb.inst_results(call)[0]
            }
            EntryMode::DirectMain => {
                let tramp_ref = object_module.declare_func_in_func(tramp_id, fb.func);
                let call = fb.ins().call(tramp_ref, &[]);
                fb.inst_results(call)[0]
            }
            EntryMode::Library => {
                return Err(CodegenError::Module(
                    "cannot emit C `main` entry wrapper in EntryMode::Library".to_owned(),
                ));
            }
        };

        fb.ins().return_(&[exit_code]);
        fb.finalize(object_module.target_config());
    }

    let main_ir = ctx.func.display().to_string();
    cranelift_codegen::verify_function(&ctx.func, object_module.isa()).map_err(|e| {
        CodegenError::ClifVerify {
            symbol: "main".to_owned(),
            details: e.to_string(),
            clif: main_ir.clone(),
        }
    })?;
    clif_dumps.push(("main".to_owned(), main_ir));
    object_module
        .define_function(main_id, &mut ctx)
        .map_err(|e| CodegenError::Module(e.to_string()))?;
    object_module.clear_context(&mut ctx);

    Ok(clif_dumps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_29_rt_batt_runtime_signatures_registered() {
        let expected: &[(&str, usize, usize)] = &[
            ("rt_batt_crypto_random_bytes", 1, 1),
            ("rt_batt_hash_digest", 2, 1),
            ("rt_batt_hash_hmac", 3, 1),
            ("rt_batt_crypto_hkdf_sha256", 4, 1),
            ("rt_batt_crypto_aead_seal", 5, 1),
            ("rt_batt_crypto_aead_open", 5, 1),
            ("rt_batt_crypto_ed25519_pubkey", 1, 1),
            ("rt_batt_crypto_ed25519_sign", 2, 1),
            ("rt_batt_crypto_ed25519_verify", 3, 1),
            ("rt_batt_crypto_x25519_pubkey", 1, 1),
            ("rt_batt_crypto_x25519_dh", 2, 1),
            ("rt_batt_crypto_argon2id_hash", 5, 1),
            ("rt_batt_crypto_argon2id_verify", 2, 1),
            ("rt_batt_compress", 3, 1),
            ("rt_batt_decompress", 3, 1),
            ("rt_batt_regex_validate", 2, 1),
            ("rt_batt_regex_is_match", 3, 1),
            ("rt_batt_regex_find_all", 4, 1),
            ("rt_batt_regex_captures", 3, 1),
            ("rt_batt_regex_replace", 5, 1),
            ("rt_batt_regex_split", 4, 1),
            ("rt_batt_fs_op", 5, 1),
            ("rt_batt_watch_poll", 2, 1),
            ("rt_batt_datetime_now_utc", 0, 1),
            ("rt_batt_datetime_tz_info", 2, 1),
            ("rt_batt_sqlite_open", 2, 1),
            ("rt_batt_sqlite_close", 1, 1),
            ("rt_batt_sqlite_query", 3, 1),
            ("rt_batt_http_exchange", 3, 1),
            ("rt_batt_math_unary", 2, 1),
            ("rt_batt_math_binary", 3, 1),
            ("rt_batt_bignum_op", 5, 1),
            ("rt_batt_bignum_str_op", 4, 1),
            ("rt_batt_mem_ct_eq", 2, 1),
            ("rt_batt_mem_wipe_handle", 1, 1),
            ("rt_batt_tls_client_new", 2, 1),
            ("rt_batt_tls_server_new", 3, 1),
            ("rt_batt_tls_io", 3, 1),
            ("rt_batt_tls_free", 1, 1),
            ("rt_batt_tls_self_signed_cert", 1, 1),
            ("rt_batt_process_run", 1, 1),
            ("rt_batt_process_spawn", 1, 1),
            ("rt_batt_process_child_io", 4, 1),
            ("rt_batt_process_env_op", 2, 1),
        ];
        assert_eq!(expected.len(), 44);
        for &(sym, n_params, n_rets) in expected {
            let sig = known_runtime_signature(sym, CallConv::AppleAarch64)
                .unwrap_or_else(|| panic!("missing known_runtime_signature for `{sym}`"));
            assert_eq!(sig.params.len(), n_params, "param count mismatch for {sym}");
            assert_eq!(sig.returns.len(), n_rets, "return count mismatch for {sym}");
        }
    }
}
