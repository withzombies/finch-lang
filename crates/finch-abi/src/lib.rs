//! Shared ABI contracts between the Finch compiler (`finch-codegen`, `finch-mir`,
//! `finch-sema`, `finch-bindgen`) and the native runtime (`finch-rt`).

/// A release tag versions the complete toolchain, including the cache keys
/// used by both drivers. Local builds default to the workspace version.
pub const TOOLCHAIN_VERSION: &str = match option_env!("FINCH_RELEASE_VERSION") {
    Some(version) if !version.is_empty() => version,
    _ => env!("CARGO_PKG_VERSION"),
};

/// How many arrays and objects `json.encode` and `json.decode` accept inside
/// each other unless the caller names a limit. A codec calls itself once for
/// each level and needs about 1 KiB of stack for it, so any text costs its
/// task at most about 1 MiB. Hand-written documents stay far below it. The
/// other text formats of the standard library use the same number.
pub const CODEC_MAX_DEPTH: i64 = 1_000;

pub mod arithmetic;
pub mod builtins;
pub mod changes;
pub mod child;
pub mod collections;
pub mod counts;
pub mod descriptor;
pub mod draws;
pub mod fnv;
pub mod formatting;
pub mod future;
pub mod hash_seed;
pub mod header;
pub mod int_range;
#[cfg(any(kani, feature = "kani-check"))]
pub mod kani_proofs;
pub mod packed;
pub mod prelude_cases;
pub mod shim_buf;
pub mod shim_desc;
pub mod status;
pub mod symbols;
pub mod target;
pub mod tbb;
pub mod test_case;
pub mod traps;

pub use descriptor::{
    DestroyFieldsFn, DropHookFn, ExistentialBox, MethodPtr, PromoteChildrenFn, TypeDesc, TypeFlags,
    VisitCallbackFn, VisitStrongFn, WitnessTable, noop_visit_strong,
};
pub use header::{
    BUFFER_HEADER_SIZE, BufferHeader, CACHE_LINE_BYTES, CycleColor, DESC_BUFFERED_BIT,
    DESC_COLOR_MASK, DESC_TAG_MASK, EMPTY_BUFFER_HANDLE, EMPTY_OBJ_HANDLE, MAX_STRONG_COUNT,
    MUTEX_VALUE_OFFSET, OBJ_HEADER_ALIGN, OBJ_HEADER_SIZE, ObjHeader, RcMode, UNCOUNTED,
    aligned_payload_offset, buffer_cap, buffer_data_ptr, buffer_len, is_empty_buffer_handle,
    pack_tagged_desc, unpack_buffered, unpack_cycle_color, unpack_desc_ptr,
};
pub use status::{
    ABI_VERSION, BUILTIN_SUSPEND_CANCELLED, CHECKED_CALL_CANCELLED, CHECKED_CALL_OK,
    CODEC_PARSE_DUPLICATE_KEY, CallStatus, DEFAULT_TASK_STACK_BYTES, GUARD_PAGE_BYTES_LINUX,
    GUARD_PAGE_BYTES_MACOS_ARM64, OUTCOME_FLAG_PAYLOAD_INITIALIZED, OUTCOME_FLAG_TARGETED_CANCEL,
    OUTCOME_FLAGS_OFFSET, OUTCOME_HEADER_SIZE, OUTCOME_PAYLOAD_SIZE_OFFSET,
    OUTCOME_SCOPE_ID_OFFSET, OUTCOME_STATUS_OFFSET, OutcomeHeader, REGISTER_PAYLOAD_MAX_BYTES,
    STACK_ALIGNMENT_BYTES,
};
pub use symbols::{
    ALL_RUNTIME_SYMBOLS, INLINE_RUNTIME_SYMBOLS, RuntimeSymbol, is_inline, lookup_runtime_symbol,
};
pub use target::{SupportedTarget, TargetError};
pub use tbb::{
    CANCELLATION_TYPE_ID, FEEDER_TYPE_ID, POOL_TYPE_ID, RtAcceptThunk, RtBinaryThunk, RtBodyThunk,
    RtNullaryThunk, RtUnaryThunk, STREAM_CURSOR_TYPE_ID, STREAM_TYPE_ID, TBB_HANDLE_TYPE_IDS,
};
