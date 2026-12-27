//! End-to-end native Mach-O arm64 compilation, linking, and execution tests.
//!
//! Compiles real `MirModule`s through `finch-codegen`, links them via the host
//! C compiler driver (`cc`) against a self-contained C mock runtime static archive
//! (`libmock_finch_rt.a`), copies the resulting native executables into an isolated
//! clean directory under `/tmp`, executes them, and verifies stdout, exit status,
//! overflow trap signals, ARC destruction callbacks, closures, witness dispatch,
//! 3-exit `Ok | Err | Cancel` propagation, and clean missing-runtime diagnostics.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use finch_abi::{TypeFlags, symbols};
use finch_codegen::{
    CodegenOptions, EntryMode, LinkError, LinkOptions, OptLevel, OutcomeAllocation,
    SupportedTarget, compile_module, link_executable,
};
use finch_diagnostics::Span;
use finch_mir::{
    AggregateKind, BinaryOp, ClassKind, EnumShape, EnumVariantDef, FieldDef, FuncId, LocalId,
    MirBuilder, MirCallee, MirConst, MirModule, MirType, Operand, Place, Rvalue, TraitId, UnaryOp,
};
use tempfile::TempDir;

/// Minimal C implementation of the Finch runtime ABI (`TypeDesc`, `ObjHeader`,
/// `OutcomeHeader`, ARC, weak refs, arrays, strings, `rt_runtime_main`, `rt_print_*`).
const MOCK_RUNTIME_C: &str = r#"
#include <stdint.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdbool.h>

typedef void (*VisitCallbackFn)(void *child, void *ctx);
typedef void (*DropHookFn)(uint8_t *payload);
typedef void (*DestroyFieldsFn)(uint8_t *payload);
typedef void (*VisitStrongFn)(uint8_t *payload, VisitCallbackFn cb, void *ctx);
typedef void (*PromoteChildrenFn)(uint8_t *payload);

typedef struct {
    uint64_t type_id;
    size_t size;
    size_t align;
    size_t payload_offset;
    uint32_t flags;
    DropHookFn drop_hook;
    DestroyFieldsFn destroy_fields;
    VisitStrongFn visit_strong;
    PromoteChildrenFn promote_children;
} TypeDesc;

typedef struct {
    intptr_t count;
    uintptr_t tagged_desc;
} ObjHeader;

typedef struct {
    uint8_t status;
    uint8_t flags;
    uint16_t reserved;
    uint32_t payload_size;
    uint64_t scope_id;
} OutcomeHeader;

typedef struct {
    size_t elem_size;
    size_t elem_align;
    void (*retain)(uint8_t *elem);
    void (*release)(uint8_t *elem);
    void (*visit_strong)(uint8_t *elem, VisitCallbackFn cb, void *ctx);
    uint8_t is_send;
    uint8_t reaches_cycle;
} ElemOps;

typedef struct {
    ObjHeader header;
    size_t len;
    size_t cap;
    size_t foreign_borrows;
    ElemOps ops;
    size_t layout[3];
    // Generated code reads elements here, see array_data_offset in finch-abi.
    uint8_t data[];
} MockArray;

static long g_live_allocs = 0;

void rt_print_i64(int64_t val) {
    printf("%lld\n", (long long)val);
    fflush(stdout);
}

void rt_print_u64(uint64_t val) {
    printf("%llu\n", (unsigned long long)val);
    fflush(stdout);
}

void rt_print_bool(uint8_t val) {
    printf("%s\n", val ? "true" : "false");
    fflush(stdout);
}

void rt_print_live_allocs(void) {
    printf("live=%ld\n", g_live_allocs);
    fflush(stdout);
}

void *rt_alloc_obj(const TypeDesc *desc) {
    if (!desc) abort();
    size_t sz = desc->size < sizeof(ObjHeader) ? sizeof(ObjHeader) : desc->size;
    ObjHeader *obj = (ObjHeader *)calloc(1, sz);
    if (!obj) abort();
    obj->count = 1;
    obj->tagged_desc = (uintptr_t)desc;
    g_live_allocs++;
    return obj;
}

void rt_rc_inc(void *raw) {
    if (!raw) return;
    ObjHeader *obj = (ObjHeader *)raw;
    if (obj->count > 0) obj->count++;
    else if (obj->count < 0) obj->count--;
}

static void rc_dec_common(void *raw) {
    if (!raw) return;
    ObjHeader *obj = (ObjHeader *)raw;
    if (obj->count > 0) {
        obj->count--;
        if (obj->count > 0) return;
    } else if (obj->count < 0) {
        obj->count++;
        if (obj->count < 0) return;
    } else {
        return;
    }
    const TypeDesc *desc = (const TypeDesc *)(obj->tagged_desc & ~(uintptr_t)7);
    uint8_t *payload = ((uint8_t *)obj) + desc->payload_offset;
    if (desc->drop_hook) {
        desc->drop_hook(payload);
    }
    if (desc->destroy_fields) {
        desc->destroy_fields(payload);
    }
    g_live_allocs--;
    free(obj);
}

void rt_rc_dec(void *raw) { rc_dec_common(raw); }
void rt_rc_dec_acyclic(void *raw) { rc_dec_common(raw); }
void rt_rc_dec_cyclic(void *raw) { rc_dec_common(raw); }

uint8_t rt_rc_is_unique(const void *raw) {
    if (!raw) return 0;
    const ObjHeader *obj = (const ObjHeader *)raw;
    return (obj->count == 1 || obj->count == -1) ? 1 : 0;
}

void rt_make_shared(void *raw) {
    if (!raw) return;
    ObjHeader *obj = (ObjHeader *)raw;
    if (obj->count > 0) obj->count = -obj->count;
    const TypeDesc *desc = (const TypeDesc *)(obj->tagged_desc & ~(uintptr_t)7);
    if (desc->promote_children) {
        desc->promote_children(((uint8_t *)obj) + desc->payload_offset);
    }
}

void rt_make_shared_leaves(void *raw) { rt_make_shared(raw); }
size_t rt_flush_suspects(void *suspects) { (void)suspects; return 0; }

// The Rust allocator requires the same Layout at deallocation. Plain
// free() would hide a caller overwriting its capacity with the callee's.
typedef struct {
    uint32_t allocated;
    _Alignas(16) OutcomeHeader header;
} MockOutcome;

void *rt_outcome_new(uint32_t payload_size) {
    MockOutcome *record = calloc(1, sizeof(MockOutcome) + payload_size);
    if (!record) abort();
    record->allocated = payload_size;
    record->header.payload_size = payload_size;
    return &record->header;
}

void rt_outcome_free(void *outcome) {
    if (!outcome) return;
    MockOutcome *record = (MockOutcome *)((uint8_t *)outcome - offsetof(MockOutcome, header));
    if (record->header.payload_size != record->allocated) {
        fprintf(stderr, "outcome capacity changed from %u to %u (status %u)\n",
            record->allocated, record->header.payload_size, record->header.status);
        exit(91);
    }
    free(record);
}

typedef struct {
    void *target;
} MockWeakSlot;

void rt_weak_store(void **slot, void *target) {
    if (!slot) return;
    *slot = target;
}

void *rt_weak_load(void **slot) {
    if (!slot || !*slot) return NULL;
    rt_rc_inc(*slot);
    return *slot;
}

void rt_weak_clear(void **slot) {
    if (!slot) return;
    *slot = NULL;
}

void rt_weak_destroy(void **slot) {
    if (!slot) return;
    *slot = NULL;
}

uint32_t *rt_poll_word(void) { static uint32_t word = 0; return &word; }
uint8_t rt_poll_check(void *task) { (void)task; return 0; }
uint8_t rt_scoped_mask_set(void *task, uint8_t masked) { (void)task; (void)masked; return 0; }
void rt_key_callback_set(uint8_t begins) { (void)begins; }
void rt_held_cancel(void) { fputs("held cancel\n", stderr); exit(9); }
// A join that reports a cancellation, for the test of a held one.
void *rt_par_claim(void *task) { (void)task; return NULL; }
uint8_t rt_par_join_owned(void *task, void **slot) { (void)task; (void)slot; return 2; }
void rt_claim_finish(void *claim, uint8_t status) { (void)claim; (void)status; }
void rt_free_raw(void *raw, size_t size) { (void)size; free(raw); }

static void mock_array_destroy(uint8_t *payload) { (void)payload; }

static const TypeDesc MOCK_ARRAY_DESC = {
    .type_id = 0xA22A4,
    .size = sizeof(MockArray),
    .align = 8,
    .payload_offset = sizeof(ObjHeader),
    .flags = 0,
    .drop_hook = NULL,
    .destroy_fields = mock_array_destroy,
    .visit_strong = NULL,
    .promote_children = NULL,
};

void *rt_array_new(size_t cap, const ElemOps *ops) {
    if (cap == 0) return NULL;
    MockArray *arr = (MockArray *)calloc(1, sizeof(MockArray) + cap * ops->elem_size);
    if (!arr) abort();
    arr->header.count = 1;
    arr->header.tagged_desc = (uintptr_t)&MOCK_ARRAY_DESC;
    g_live_allocs++;
    arr->len = 0;
    arr->cap = cap;
    arr->ops = *ops;
    return arr;
}

size_t rt_array_len(const void *raw) {
    if (!raw) return 0;
    return ((const MockArray *)raw)->len;
}

void rt_array_get(const void *raw, size_t idx, uint8_t *out) {
    const MockArray *arr = (const MockArray *)raw;
    if (!arr || idx >= arr->len) abort();
    memcpy(out, arr->data + idx * arr->ops.elem_size, arr->ops.elem_size);
}

void *rt_array_set(void *raw, size_t idx, const uint8_t *elem) {
    MockArray *old_arr = (MockArray *)raw;
    if (!old_arr || idx >= old_arr->len) abort();
    // Always allocate a fresh CoW clone and release the old buffer so tests prove
    // that generated code writes back `new_handle` to the array's real storage slot!
    MockArray *cloned = (MockArray *)rt_array_new(old_arr->cap, &old_arr->ops);
    cloned->len = old_arr->len;
    memcpy(cloned->data, old_arr->data, old_arr->len * old_arr->ops.elem_size);
    memcpy(cloned->data + idx * cloned->ops.elem_size, elem, cloned->ops.elem_size);
    rc_dec_common(old_arr);
    return cloned;
}

void *rt_array_push(void *raw, const uint8_t *elem, const ElemOps *ops) {
    MockArray *arr = (MockArray *)raw;
    if (!arr) arr = (MockArray *)rt_array_new(4, ops);
    if (arr->len >= arr->cap) {
        arr->cap *= 2;
        arr = (MockArray *)realloc(arr, sizeof(MockArray) + arr->cap * arr->ops.elem_size);
        if (!arr) abort();
    }
    memcpy(arr->data + arr->len * arr->ops.elem_size, elem, arr->ops.elem_size);
    arr->len++;
    return arr;
}

// Force every non-leaf through the compiler's cold adapter. Real
// segment switching is tested by the runtime and Finch stress suite.
uintptr_t rt_stack_remaining(void) { return 0; }
void rt_stack_call(uintptr_t needed, int32_t (*thunk)(void *), void *packet, void *frame) {
    (void)frame;
    if (needed == 0 || thunk(packet) != 0) abort();
}

typedef int32_t (*EntryFn)(void);
int32_t FINCH_RUNTIME_MAIN(int32_t argc, const char *const *argv, EntryFn entry,
                           uint8_t has_seed, uint64_t hash_seed) {
    (void)has_seed;
    (void)hash_seed;
    (void)argc;
    (void)argv;
    if (!entry) return 1;
    return entry();
}
"#;

/// Builds `libmock_finch_rt.a` inside `dir` using host `cc` and `ar`.
fn build_mock_runtime_archive(dir: &Path) -> PathBuf {
    let c_path = dir.join("mock_rt.c");
    let obj_path = dir.join("mock_rt.o");
    let lib_path = dir.join("libmock_finch_rt.a");
    fs::write(&c_path, MOCK_RUNTIME_C).expect("write mock_rt.c");

    let cc_status = Command::new("cc")
        .arg(format!("-DFINCH_RUNTIME_MAIN={}", symbols::RT_RUNTIME_MAIN))
        .args(["-O2", "-c"])
        .arg(&c_path)
        .arg("-o")
        .arg(&obj_path)
        .status()
        .expect("invoke cc for mock runtime");
    assert!(cc_status.success(), "cc failed compiling mock runtime");

    let ar_status = Command::new("ar")
        .args(["rcs"])
        .arg(&lib_path)
        .arg(&obj_path)
        .status()
        .expect("invoke ar for mock runtime");
    assert!(
        ar_status.success(),
        "ar failed creating mock runtime archive"
    );

    lib_path
}

/// Compiles `module`, links it with `mock_rt_lib`, copies the executable into a
/// clean isolated temp directory, runs it from that clean directory, and returns
/// `(exit_code_option, stdout, stderr)`.
fn compile_link_and_run(
    module: &MirModule,
    cg_opts: CodegenOptions,
    mock_rt_lib: &Path,
) -> (Option<i32>, String, String) {
    let build_dir = TempDir::new().expect("temp build dir");
    let exec_dir = TempDir::new().expect("clean exec dir");

    let compiled = compile_module(module, &cg_opts).expect("compile_module failed");
    let bin_path = build_dir.path().join("prog");
    let link_opts = LinkOptions::new(cg_opts.target, &bin_path).with_runtime_lib(mock_rt_lib);
    link_executable(&compiled, &link_opts, build_dir.path()).expect("link_executable failed");

    // Copy binary to an isolated clean directory and execute without build dir context.
    let isolated_bin = exec_dir.path().join("prog");
    fs::copy(&bin_path, &isolated_bin).expect("copy binary to clean dir");

    let output = {
        let mut attempts = 0;
        loop {
            match Command::new(&isolated_bin)
                .current_dir(exec_dir.path())
                .output()
            {
                Ok(out) => break out,
                Err(err)
                    if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 8 =>
                {
                    attempts += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(err) => panic!("execute native Finch binary: {err:?}"),
            }
        }
    };

    (
        output.status.code(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn native_milestone1_add_19_23_prints_42_both_entry_modes() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    // Build Milestone 1 program (`guide/src/getting-started.md#running-single-file-scripts-with-finchc`):
    //   func add(_ a: Int, _ b: Int) -> Int { return a + b }
    //   func main() { let answer = add(19, 23); print(answer) }
    let mut m = MirModule::new("hello_42");

    let mut b_add = MirBuilder::new_function(
        FuncId::new(0),
        "add",
        vec![
            (Some("a".into()), MirType::i64(), Span::DUMMY),
            (Some("b".into()), MirType::i64(), Span::DUMMY),
        ],
        MirType::i64(),
        Span::DUMMY,
    );
    b_add.func_mut().is_cancellable = false;
    b_add.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(LocalId::new(1)),
            rhs: Operand::copy_local(LocalId::new(2)),
        },
        Span::DUMMY,
    );
    b_add.ret(Span::DUMMY);
    let add_id = m.add_function(b_add.finish());

    let mut b_main = MirBuilder::new_function(
        FuncId::new(1),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b_main.func_mut().is_cancellable = false;
    let answer = b_main.new_temp(MirType::i64(), Some("answer".into()), Span::DUMMY);
    let bb1 = b_main.new_block();
    let bb2 = b_main.new_block();
    b_main.call(
        MirCallee::Direct(add_id),
        vec![Operand::const_i64(19), Operand::const_i64(23)],
        Some(Place::local(answer)),
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb1);
    b_main.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(answer)],
        None,
        bb2,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb2);
    b_main.ret(Span::DUMMY);
    let main_id = m.add_function(b_main.finish());
    m.entry_fn = Some(main_id);

    // 1. Test EntryMode::RuntimeMain (through `rt_runtime_main`).
    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "42\n");

    // 2. Test EntryMode::DirectMain + `keep_object` inspection path.
    let build_dir = TempDir::new().unwrap();
    let obj_keep = build_dir.path().join("inspect.o");
    let bin_path = build_dir.path().join("hello_42_direct");
    let opts = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::DirectMain);
    let compiled = compile_module(&m, &opts).unwrap();
    let linked = link_executable(
        &compiled,
        &LinkOptions::new(opts.target, &bin_path)
            .with_runtime_lib(&mock_rt)
            .with_keep_object(&obj_keep),
        build_dir.path(),
    )
    .unwrap();
    assert_eq!(linked.kept_object_path.as_deref(), Some(obj_keep.as_path()));
    assert!(obj_keep.is_file());
    let out = Command::new(&bin_path).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "42\n");
}

/// Helper building a 1-function binary that evaluates one binary op on two constants and prints it.
fn build_single_binary_op_module(op: BinaryOp, lhs: MirConst, rhs: MirConst) -> MirModule {
    let ty = lhs.ty();
    let mut m = MirModule::new("op_test");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;
    let a = b.new_temp(ty.clone(), Some("a".into()), Span::DUMMY);
    let rhs_l = b.new_temp(ty.clone(), Some("b".into()), Span::DUMMY);
    let res = b.new_temp(ty.clone(), Some("res".into()), Span::DUMMY);
    let wide = b.new_temp(MirType::i64(), Some("wide".into()), Span::DUMMY);

    // Put constants through locals so Cranelift executes runtime arithmetic instructions.
    b.assign(a, Rvalue::Use(Operand::Const(lhs)), Span::DUMMY);
    b.assign(rhs_l, Rvalue::Use(Operand::Const(rhs)), Span::DUMMY);
    b.assign(
        res,
        Rvalue::BinaryOp {
            op,
            lhs: Operand::copy_local(a),
            rhs: Operand::copy_local(rhs_l),
        },
        Span::DUMMY,
    );
    match ty {
        MirType::Int { bits: 64, .. } => {
            b.assign(wide, Rvalue::Use(Operand::move_local(res)), Span::DUMMY);
        }
        _ => {
            b.assign(
                wide,
                Rvalue::UnaryOp {
                    op: UnaryOp::IntCast {
                        to_bits: 64,
                        to_signed: false,
                    },
                    operand: Operand::move_local(res),
                },
                Span::DUMMY,
            );
        }
    }
    let bb1 = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(wide)],
        None,
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb1);
    b.ret(Span::DUMMY);
    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);
    m
}

#[test]
fn native_checked_arithmetic_traps_in_all_opt_levels_and_wrapping_succeeds() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    // 1. Checked overflow trap cases (tested at both OptLevel::None and OptLevel::Speed!).
    let trap_cases: Vec<(&str, BinaryOp, MirConst, MirConst)> = vec![
        (
            "i64::MAX + 1",
            BinaryOp::Add,
            MirConst::i64(i64::MAX),
            MirConst::i64(1),
        ),
        (
            "i64::MIN - 1",
            BinaryOp::Sub,
            MirConst::i64(i64::MIN),
            MirConst::i64(1),
        ),
        (
            "i64::MIN * -1",
            BinaryOp::Mul,
            MirConst::i64(i64::MIN),
            MirConst::i64(-1),
        ),
        (
            "u8::MAX + 1",
            BinaryOp::Add,
            MirConst::Int {
                value: 255,
                bits: 8,
                signed: false,
            },
            MirConst::Int {
                value: 1,
                bits: 8,
                signed: false,
            },
        ),
        ("42 / 0", BinaryOp::Div, MirConst::i64(42), MirConst::i64(0)),
        (
            "i64::MIN / -1",
            BinaryOp::Div,
            MirConst::i64(i64::MIN),
            MirConst::i64(-1),
        ),
        (
            "i64::MIN % -1",
            BinaryOp::Rem,
            MirConst::i64(i64::MIN),
            MirConst::i64(-1),
        ),
    ];

    for opt_level in [OptLevel::None, OptLevel::Speed] {
        for (label, op, lhs, rhs) in &trap_cases {
            let m = build_single_binary_op_module(*op, lhs.clone(), rhs.clone());
            let opts = CodegenOptions::host()
                .unwrap()
                .with_opt_level(opt_level)
                .with_entry_mode(EntryMode::DirectMain);
            let (code, stdout, _) = compile_link_and_run(&m, opts, &mock_rt);
            assert_ne!(
                code,
                Some(0),
                "expected trap for `{label}` at {opt_level:?}, got exit 0 (stdout={stdout:?})"
            );
        }
    }

    // 2. Wrapping arithmetic cases (`255u8 &+ 1 == 0`, `0u8 &- 1 == 255`, `255u8 &* 2 == 254`).
    let wrap_cases: Vec<(&str, BinaryOp, MirConst, MirConst, &str)> = vec![
        (
            "255u8 &+ 1",
            BinaryOp::WrapAdd,
            MirConst::Int {
                value: 255,
                bits: 8,
                signed: false,
            },
            MirConst::Int {
                value: 1,
                bits: 8,
                signed: false,
            },
            "0\n",
        ),
        (
            "0u8 &- 1",
            BinaryOp::WrapSub,
            MirConst::Int {
                value: 0,
                bits: 8,
                signed: false,
            },
            MirConst::Int {
                value: 1,
                bits: 8,
                signed: false,
            },
            "255\n",
        ),
        (
            "255u8 &* 2",
            BinaryOp::WrapMul,
            MirConst::Int {
                value: 255,
                bits: 8,
                signed: false,
            },
            MirConst::Int {
                value: 2,
                bits: 8,
                signed: false,
            },
            "254\n",
        ),
    ];

    for (label, op, lhs, rhs, expected_out) in wrap_cases {
        let m = build_single_binary_op_module(op, lhs, rhs);
        let opts = CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::DirectMain);
        let (code, stdout, stderr) = compile_link_and_run(&m, opts, &mock_rt);
        assert_eq!(code, Some(0), "`{label}` failed: {stderr}");
        assert_eq!(stdout, expected_out, "wrong output for `{label}`");
    }
}

#[test]
fn native_loop_array_sum_and_diamond_cfg() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    // Build an array literal [10, 20, 12], sum via indexed loop with PollCheck -> 42.
    let mut m = MirModule::new("loop_exec");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;

    let arr = b.new_local(
        MirType::array(MirType::i64()),
        false,
        Some("arr".into()),
        Span::DUMMY,
    );
    let len = b.new_temp(MirType::i64(), Some("len".into()), Span::DUMMY);
    let idx = b.new_local(MirType::i64(), true, Some("idx".into()), Span::DUMMY);
    let sum = b.new_local(MirType::i64(), true, Some("sum".into()), Span::DUMMY);
    let cond = b.new_temp(MirType::Bool, Some("cond".into()), Span::DUMMY);
    let elem = b.new_temp(MirType::i64(), Some("elem".into()), Span::DUMMY);

    let bb_after_len = b.new_block();
    let bb_hdr = b.new_block();
    let bb_body = b.new_block();
    let bb_done = b.new_block();
    let bb_exit = b.new_block();

    b.assign(
        arr,
        Rvalue::Aggregate {
            kind: AggregateKind::Array(MirType::i64()),
            operands: vec![
                Operand::const_i64(10),
                Operand::const_i64(20),
                Operand::const_i64(12),
            ],
        },
        Span::DUMMY,
    );
    b.call(
        MirCallee::runtime(symbols::RT_ARRAY_LEN),
        vec![Operand::copy_local(arr)],
        Some(Place::local(len)),
        bb_after_len,
        None,
        None,
        false,
        Span::DUMMY,
    );

    b.switch_to_block(bb_after_len);
    b.assign(idx, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);
    b.assign(sum, Rvalue::Use(Operand::const_i64(0)), Span::DUMMY);
    b.goto(bb_hdr, Span::DUMMY);

    b.switch_to_block(bb_hdr);
    b.assign(
        cond,
        Rvalue::BinaryOp {
            op: BinaryOp::Lt,
            lhs: Operand::copy_local(idx),
            rhs: Operand::copy_local(len),
        },
        Span::DUMMY,
    );
    b.switch_int(
        Operand::move_local(cond),
        vec![(1, bb_body)],
        bb_done,
        Span::DUMMY,
    );

    b.switch_to_block(bb_body);
    b.assign(
        elem,
        Rvalue::Use(Operand::Copy(Place::local(arr).index(idx))),
        Span::DUMMY,
    );
    b.assign(
        sum,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(sum),
            rhs: Operand::move_local(elem),
        },
        Span::DUMMY,
    );
    b.assign(
        idx,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(idx),
            rhs: Operand::const_i64(1),
        },
        Span::DUMMY,
    );
    b.poll_check(Span::DUMMY);
    b.goto(bb_hdr, Span::DUMMY);

    b.switch_to_block(bb_done);
    b.rc_dec(arr, false, Span::DUMMY);
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::copy_local(sum)],
        None,
        bb_exit,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_exit);
    b.ret(Span::DUMMY);

    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "42\n");
}

/// A table of the runtime is made when a call first passes it. The pushes ask
/// for the table of `UInt8` and of `Int`, and a second function that pushes
/// bytes gets the table of the first. A type that is only named gets none:
/// `finch_main` declares a `[Bool]`, a `Set<Float64>` and a
/// `Dict<Float64, Int>` that no runtime call receives. A `Float64` key has no
/// hash or equality function here, so a table for either would be an error.
#[test]
fn native_tables_are_made_for_the_calls_that_pass_them() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());
    let mut m = MirModule::new("tables_exec");

    // Appends `values` to an empty array of `item` and prints the count and
    // the last element.
    let mut pushes = |name: &str, item: MirType, bits: u8, values: [i64; 2]| {
        let id = m.next_func_id();
        let mut b = MirBuilder::new_function(id, name, vec![], MirType::Void, Span::DUMMY);
        b.func_mut().is_cancellable = false;
        let array = MirType::array(item.clone());
        let mut items = b.new_local(array.clone(), true, Some("items".into()), Span::DUMMY);
        b.assign(
            items,
            Rvalue::Aggregate {
                kind: AggregateKind::Array(item.clone()),
                operands: vec![],
            },
            Span::DUMMY,
        );
        for value in values {
            let element = b.new_temp(item.clone(), None, Span::DUMMY);
            let cast = Rvalue::int_cast(bits, bits == 64, Operand::const_i64(value));
            b.assign(element, cast, Span::DUMMY);
            let longer = b.new_temp(array.clone(), None, Span::DUMMY);
            let next = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_ARRAY_PUSH),
                vec![
                    Operand::move_local(items),
                    Operand::move_local(element),
                    Operand::NULL,
                ],
                Some(Place::local(longer)),
                next,
                None,
                None,
                false,
                Span::DUMMY,
            );
            b.switch_to_block(next);
            items = longer;
        }
        let count = b.new_temp(MirType::i64(), None, Span::DUMMY);
        let last = b.new_temp(MirType::i64(), None, Span::DUMMY);
        let element = b.new_temp(item, None, Span::DUMMY);
        let wide = b.new_temp(MirType::i64(), None, Span::DUMMY);
        let print = |b: &mut MirBuilder, value: LocalId| {
            let next = b.new_block();
            b.call(
                MirCallee::runtime(symbols::RT_PRINT_I64),
                vec![Operand::copy_local(value)],
                None,
                next,
                None,
                None,
                false,
                Span::DUMMY,
            );
            b.switch_to_block(next);
        };
        let counted = b.new_block();
        b.call(
            MirCallee::runtime(symbols::RT_ARRAY_LEN),
            vec![Operand::copy_local(items)],
            Some(Place::local(count)),
            counted,
            None,
            None,
            false,
            Span::DUMMY,
        );
        b.switch_to_block(counted);
        print(&mut b, count);
        b.assign(last, Rvalue::Use(Operand::const_i64(1)), Span::DUMMY);
        b.assign(
            element,
            Rvalue::Use(Operand::Copy(Place::local(items).index(last))),
            Span::DUMMY,
        );
        let cast = Rvalue::int_cast(64, true, Operand::move_local(element));
        b.assign(wide, cast, Span::DUMMY);
        print(&mut b, wide);
        b.rc_dec(items, false, Span::DUMMY);
        b.ret(Span::DUMMY);
        m.add_function(b.finish())
    };
    let bytes = pushes("bytes", MirType::u8(), 8, [7, 200]);
    let words = pushes("words", MirType::i64(), 64, [1 << 40, -5]);
    let again = pushes("again", MirType::u8(), 8, [1, 2]);

    let id = m.next_func_id();
    let mut b = MirBuilder::new_function(id, "finch_main", vec![], MirType::Void, Span::DUMMY);
    b.func_mut().is_cancellable = false;
    let float_keys = MirType::dict(MirType::Float64, MirType::i64());
    for (name, named_only) in [
        ("flags", MirType::array(MirType::Bool)),
        ("floats", MirType::set(MirType::Float64)),
        ("by_float", float_keys),
    ] {
        b.new_local(named_only, false, Some(name.into()), Span::DUMMY);
    }
    for callee in [bytes, words, again] {
        let next = b.new_block();
        b.call(
            MirCallee::Direct(callee),
            vec![],
            None,
            next,
            None,
            None,
            false,
            Span::DUMMY,
        );
        b.switch_to_block(next);
    }
    let done = b.new_block();
    b.call(
        MirCallee::foreign("rt_print_live_allocs"),
        vec![],
        None,
        done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(done);
    b.ret(Span::DUMMY);
    m.entry_fn = Some(m.add_function(b.finish()));

    let options = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::RuntimeMain);
    // One table for each element type that was pushed, numbered by the first
    // request, and no table of any kind for the three types only named.
    use object::{Object, ObjectSymbol};
    let compiled = finch_codegen::compile_module(&m, &options).expect("native compilation");
    let file = object::File::parse(compiled.object_bytes.as_slice()).expect("object file");
    let mut tables: Vec<_> = file
        .symbols()
        .filter_map(|symbol| {
            let name = symbol.name().ok()?;
            let table = &name[name.find("__finch_")?..];
            table.contains("_ops_").then(|| table.to_owned())
        })
        .collect();
    tables.sort();
    assert_eq!(tables, ["__finch_elem_ops_0", "__finch_elem_ops_1"]);

    let (code, stdout, stderr) = compile_link_and_run(&m, options, &mock_rt);
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "2\n200\n2\n-5\n2\n2\nlive=0\n");
}

#[test]
fn native_closure_capture_and_witness_table_dispatch() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    let mut m = MirModule::new("closure_witness_exec");
    m.lends_receivers = true;

    // Closure env class layout: captures [offset: Int].
    // Closure function: fn add_offset(_1: Class(env), _2: Int) -> Int { return _1.offset + _2 }
    let env_cid = m.add_class(
        "AddEnv",
        vec![FieldDef::immutable("offset", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::ClosureEnv,
        Span::DUMMY,
    );

    let mut b_cl = MirBuilder::new_function(
        FuncId::new(0),
        "closure_add",
        vec![
            (Some("env".into()), MirType::Class(env_cid), Span::DUMMY),
            (Some("x".into()), MirType::i64(), Span::DUMMY),
        ],
        MirType::i64(),
        Span::DUMMY,
    );
    // A closure is always called with an outcome record first, and its
    // caller lends it the environment.
    b_cl.func_mut().is_cancellable = true;
    b_cl.func_mut().locals[1].is_borrowed = true;
    let off = b_cl.new_temp(MirType::i64(), Some("off".into()), Span::DUMMY);
    b_cl.assign(
        off,
        Rvalue::Use(Operand::Copy(Place::local(LocalId::new(1)).class_field(0))),
        Span::DUMMY,
    );
    b_cl.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::move_local(off),
            rhs: Operand::copy_local(LocalId::new(2)),
        },
        Span::DUMMY,
    );
    b_cl.ret(Span::DUMMY);
    let cl_fid = m.add_function(b_cl.finish());

    // Witness method: fn double_it(_1: Int) -> Int { return _1 * 2 }
    let mut b_wt = MirBuilder::new_function(
        FuncId::new(1),
        "double_it",
        vec![(Some("v".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b_wt.func_mut().is_cancellable = false;
    b_wt.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::Mul,
            lhs: Operand::copy_local(LocalId::new(1)),
            rhs: Operand::const_i64(2),
        },
        Span::DUMMY,
    );
    b_wt.ret(Span::DUMMY);
    let wt_fid = m.add_function(b_wt.finish());
    let wt_id = m.add_witness_table(
        "witness$Int$Doubler",
        TraitId::new(1),
        MirType::i64(),
        vec![wt_fid],
        TypeFlags::SHAREABLE,
    );

    // finch_main:
    //   let f = AllocClosure(closure_add, [11])
    //   let r1 = f(10)          // 21
    //   let r2 = witness(r1)    // 42
    //   RcDec(f)
    //   rt_print_i64(r2)
    //   rt_print_live_allocs()  // live=0!
    let mut b_main = MirBuilder::new_function(
        FuncId::new(2),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b_main.func_mut().is_cancellable = false;
    let closure_ty = MirType::Closure {
        params: vec![MirType::i64()],
        ret: Box::new(MirType::i64()),
        is_send: false,
    };
    let f = b_main.new_local(closure_ty, false, Some("f".into()), Span::DUMMY);
    let r1 = b_main.new_temp(MirType::i64(), Some("r1".into()), Span::DUMMY);
    let r2 = b_main.new_temp(MirType::i64(), Some("r2".into()), Span::DUMMY);

    let bb1 = b_main.new_block();
    let bb2 = b_main.new_block();
    let bb3 = b_main.new_block();
    let bb4 = b_main.new_block();
    let stopped = b_main.new_block();

    b_main.assign(
        f,
        Rvalue::AllocClosure {
            func: cl_fid,
            captures: vec![Operand::const_i64(11)],
        },
        Span::DUMMY,
    );
    b_main.call(
        MirCallee::Closure(Place::local(f)),
        vec![Operand::const_i64(10)],
        Some(Place::local(r1)),
        bb1,
        None,
        Some(stopped),
        false,
        Span::DUMMY,
    );
    // Nothing cancels this program, and its entry has no outcome record.
    b_main.switch_to_block(stopped);
    b_main.trap(finch_mir::TrapReason::Unreachable, Span::DUMMY);
    b_main.switch_to_block(bb1);
    b_main.call(
        MirCallee::Witness {
            table: wt_id,
            slot: 0,
        },
        // A call through a trait table lends its receiver.
        vec![Operand::copy_local(r1)],
        Some(Place::local(r2)),
        bb2,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb2);
    b_main.rc_dec(f, false, Span::DUMMY);
    b_main.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(r2)],
        None,
        bb3,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb3);
    b_main.call(
        MirCallee::foreign("rt_print_live_allocs"),
        vec![],
        None,
        bb4,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb4);
    b_main.ret(Span::DUMMY);

    let main_id = m.add_function(b_main.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "42\nlive=0\n");
}

#[test]
fn native_typedesc_arc_drop_hook_and_destroy_fields_cascade() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    // Class Child { id: Int } with Drop printing `id` (e.g. 200)
    // Class Parent { id: Int, child: Child } with Drop printing `id` (e.g. 100)
    // When Parent is released:
    //   1. Parent's drop_hook runs FIRST -> prints `100`
    //   2. Parent's generated destroy_fields releases `child` -> Child's drop_hook prints `200`
    //   3. live_allocs == 0!
    let mut m = MirModule::new("arc_drop_cascade");

    let child_cid = m.add_class(
        "Child",
        vec![FieldDef::immutable("id", MirType::i64())],
        true,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );
    let parent_cid = m.add_class(
        "Parent",
        vec![
            FieldDef::immutable("id", MirType::i64()),
            FieldDef::immutable("child", MirType::Class(child_cid)),
        ],
        true,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    // Child::drop(self) -> print(self.id)
    let mut b_cdrop = MirBuilder::new_function(
        FuncId::new(0),
        "child_drop",
        vec![(Some("self".into()), MirType::Class(child_cid), Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b_cdrop.func_mut().is_cancellable = false;
    let cid_val = b_cdrop.new_temp(MirType::i64(), None, Span::DUMMY);
    b_cdrop.assign(
        cid_val,
        Rvalue::Use(Operand::Copy(Place::local(LocalId::new(1)).class_field(0))),
        Span::DUMMY,
    );
    let bb_cd_end = b_cdrop.new_block();
    b_cdrop.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(cid_val)],
        None,
        bb_cd_end,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_cdrop.switch_to_block(bb_cd_end);
    b_cdrop.rc_dec(LocalId::new(1), false, Span::DUMMY);
    b_cdrop.ret(Span::DUMMY);
    let cdrop_fid = m.add_function(b_cdrop.finish());
    m.classes[child_cid.index()].drop_fn = Some(cdrop_fid);

    // Parent::drop(self) -> print(self.id)
    let mut b_pdrop = MirBuilder::new_function(
        FuncId::new(1),
        "parent_drop",
        vec![(Some("self".into()), MirType::Class(parent_cid), Span::DUMMY)],
        MirType::Void,
        Span::DUMMY,
    );
    b_pdrop.func_mut().is_cancellable = false;
    let pid_val = b_pdrop.new_temp(MirType::i64(), None, Span::DUMMY);
    b_pdrop.assign(
        pid_val,
        Rvalue::Use(Operand::Copy(Place::local(LocalId::new(1)).class_field(0))),
        Span::DUMMY,
    );
    let bb_pd_end = b_pdrop.new_block();
    b_pdrop.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(pid_val)],
        None,
        bb_pd_end,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_pdrop.switch_to_block(bb_pd_end);
    b_pdrop.rc_dec(LocalId::new(1), false, Span::DUMMY);
    b_pdrop.ret(Span::DUMMY);
    let pdrop_fid = m.add_function(b_pdrop.finish());
    m.classes[parent_cid.index()].drop_fn = Some(pdrop_fid);

    // finch_main:
    //   let c = AllocClass(Child, [200])
    //   let p = AllocClass(Parent, [100, Move(c)])
    //   RcInc(p)
    //   RcDec(p)  // refcount 2 -> 1 (no drop yet!)
    //   RcDec(p)  // refcount 1 -> 0 -> prints 100 then 200!
    //   rt_print_live_allocs() // live=0
    let mut b_main = MirBuilder::new_function(
        FuncId::new(2),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b_main.func_mut().is_cancellable = false;
    let c = b_main.new_local(
        MirType::Class(child_cid),
        false,
        Some("c".into()),
        Span::DUMMY,
    );
    let p = b_main.new_local(
        MirType::Class(parent_cid),
        false,
        Some("p".into()),
        Span::DUMMY,
    );
    let p2 = b_main.new_local(
        MirType::Class(parent_cid),
        false,
        Some("p2".into()),
        Span::DUMMY,
    );
    b_main.assign(
        c,
        Rvalue::AllocClass {
            class_id: child_cid,
            fields: vec![Operand::const_i64(200)],
        },
        Span::DUMMY,
    );
    b_main.assign(
        p,
        Rvalue::AllocClass {
            class_id: parent_cid,
            fields: vec![Operand::const_i64(100), Operand::move_local(c)],
        },
        Span::DUMMY,
    );
    b_main.rc_inc(p, Span::DUMMY);
    b_main.assign(p2, Rvalue::Use(Operand::copy_local(p)), Span::DUMMY);
    b_main.rc_dec(p2, false, Span::DUMMY);
    b_main.rc_dec(p, false, Span::DUMMY);
    let bb_done = b_main.new_block();
    b_main.call(
        MirCallee::foreign("rt_print_live_allocs"),
        vec![],
        None,
        bb_done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb_done);
    b_main.ret(Span::DUMMY);
    let main_id = m.add_function(b_main.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "100\n200\nlive=0\n");
}

/// Builds a 3-frame `ThreeExit` call chain (`finch_main -> middle -> leaf(mode)`):
/// - `mode == 0`: middle extracts `42` from the leaf tuple -> main prints `42` and exits `0`
/// - `mode == 1`: leaf `PropagateError(99)` -> middle runs err cleanup (prints `701`) and forwards error -> main exits `1`
/// - `mode == 2`: leaf `PropagateCancel` -> middle runs cancel cleanup (prints `702`) and propagates cancel -> main exits `2`
fn build_three_exit_chain_module(mode: i64) -> MirModule {
    let mut m = MirModule::new("three_exit_chain");

    // Leaf needs 24 payload bytes, middle only 8. Neither error forwarding
    // nor cancellation may transfer leaf's allocation size to middle.
    let wide = MirType::Tuple(vec![MirType::i64(); 3]);
    let mut b_leaf = MirBuilder::new_function(
        FuncId::new(0),
        "leaf",
        vec![(Some("mode".into()), MirType::i64(), Span::DUMMY)],
        wide.clone(),
        Span::DUMMY,
    );
    b_leaf.func_mut().is_cancellable = true;
    b_leaf.func_mut().error_ty = Some(MirType::i64());
    let bb_ok = b_leaf.new_block();
    let bb_err = b_leaf.new_block();
    let bb_cancel = b_leaf.new_block();
    b_leaf.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(0, bb_ok), (1, bb_err)],
        bb_cancel,
        Span::DUMMY,
    );
    b_leaf.switch_to_block(bb_ok);
    b_leaf.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Aggregate {
            kind: AggregateKind::Tuple,
            operands: vec![Operand::const_i64(42); 3],
        },
        Span::DUMMY,
    );
    b_leaf.ret(Span::DUMMY);
    b_leaf.switch_to_block(bb_err);
    b_leaf.propagate_error(Some(Operand::const_i64(99)), Span::DUMMY);
    b_leaf.switch_to_block(bb_cancel);
    b_leaf.propagate_cancel(Span::DUMMY);
    let leaf_fid = m.add_function(b_leaf.finish());

    // middle(mode: Int) -> Int throws Int (cancellable)
    let mut b_mid = MirBuilder::new_function(
        FuncId::new(1),
        "middle",
        vec![(Some("mode".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b_mid.func_mut().is_cancellable = true;
    b_mid.func_mut().error_ty = Some(MirType::i64());
    let m_ok = b_mid.new_block();
    let m_err = b_mid.new_block();
    let m_err_done = b_mid.new_block();
    let m_cancel = b_mid.new_block();
    let m_cancel_done = b_mid.new_block();

    let result = b_mid.new_temp(wide, None, Span::DUMMY);
    b_mid.call(
        MirCallee::Direct(leaf_fid),
        vec![Operand::copy_local(LocalId::new(1))],
        Some(Place::local(result)),
        m_ok,
        Some(m_err),
        Some(m_cancel),
        false,
        Span::DUMMY,
    );
    b_mid.switch_to_block(m_ok);
    b_mid.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::Copy(Place::local(result).field(0))),
        Span::DUMMY,
    );
    b_mid.ret(Span::DUMMY);

    b_mid.switch_to_block(m_err);
    b_mid.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::const_i64(701)],
        None,
        m_err_done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_mid.switch_to_block(m_err_done);
    b_mid.propagate_error(None, Span::DUMMY);

    b_mid.switch_to_block(m_cancel);
    b_mid.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::const_i64(702)],
        None,
        m_cancel_done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_mid.switch_to_block(m_cancel_done);
    b_mid.propagate_cancel(Span::DUMMY);
    let mid_fid = m.add_function(b_mid.finish());

    // finch_main() -> Void throws Int (cancellable)
    let mut b_main = MirBuilder::new_function(
        FuncId::new(2),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b_main.func_mut().is_cancellable = true;
    b_main.func_mut().error_ty = Some(MirType::i64());
    let val = b_main.new_temp(MirType::i64(), Some("val".into()), Span::DUMMY);
    let ok_bb = b_main.new_block();
    let done_bb = b_main.new_block();
    let err_bb = b_main.new_block();
    let cancel_bb = b_main.new_block();

    b_main.call(
        MirCallee::Direct(mid_fid),
        vec![Operand::const_i64(mode)],
        Some(Place::local(val)),
        ok_bb,
        Some(err_bb),
        Some(cancel_bb),
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(ok_bb);
    b_main.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(val)],
        None,
        done_bb,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(done_bb);
    b_main.ret(Span::DUMMY);

    b_main.switch_to_block(err_bb);
    b_main.propagate_error(None, Span::DUMMY);

    b_main.switch_to_block(cancel_bb);
    b_main.propagate_cancel(Span::DUMMY);

    let main_id = m.add_function(b_main.finish());
    m.entry_fn = Some(main_id);
    m
}

#[test]
fn native_three_exit_ok_err_cancel_propagation_stack_and_heap_outcomes() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    for alloc in [OutcomeAllocation::StackSlot, OutcomeAllocation::Heap] {
        // Mode 0: Ok(42) -> prints "42\n", exits 0
        let m_ok = build_three_exit_chain_module(0);
        let (code, stdout, stderr) = compile_link_and_run(
            &m_ok,
            CodegenOptions::host()
                .unwrap()
                .with_outcome_allocation(alloc)
                .with_entry_mode(EntryMode::RuntimeMain),
            &mock_rt,
        );
        assert_eq!(code, Some(0), "Ok failed ({alloc:?}): {stderr}");
        assert_eq!(stdout, "42\n");

        // Mode 1: Err(99) -> middle cleanup prints "701\n", exits 1
        let m_err = build_three_exit_chain_module(1);
        let (code, stdout, stderr) = compile_link_and_run(
            &m_err,
            CodegenOptions::host()
                .unwrap()
                .with_outcome_allocation(alloc)
                .with_entry_mode(EntryMode::RuntimeMain),
            &mock_rt,
        );
        assert_eq!(code, Some(1), "Err failed ({alloc:?}): {stderr}");
        assert_eq!(stdout, "701\n");

        // Mode 2: Cancel -> middle cleanup prints "702\n", exits 2
        let m_cancel = build_three_exit_chain_module(2);
        let (code, stdout, stderr) = compile_link_and_run(
            &m_cancel,
            CodegenOptions::host()
                .unwrap()
                .with_outcome_allocation(alloc)
                .with_entry_mode(EntryMode::RuntimeMain),
            &mock_rt,
        );
        assert_eq!(code, Some(2), "Cancel failed ({alloc:?}): {stderr}");
        assert_eq!(stdout, "702\n");
    }
}

#[test]
fn native_enum_discriminant_and_struct_sret() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    let mut m = MirModule::new("enum_and_struct");
    let opt_id = m.add_enum(
        "Optional<Int>",
        vec![
            EnumVariantDef::new(0, "none", vec![]),
            EnumVariantDef::new(1, "some", vec![MirType::i64()]),
        ],
        true,
        false,
        false,
        Span::DUMMY,
    );
    m.set_enum_shape(opt_id, EnumShape::Optional);

    // make_some(v: Int) -> Optional<Int> (Direct with sret!)
    let mut b_make = MirBuilder::new_function(
        FuncId::new(0),
        "make_some",
        vec![(Some("v".into()), MirType::i64(), Span::DUMMY)],
        MirType::Enum(opt_id),
        Span::DUMMY,
    );
    b_make.func_mut().is_cancellable = false;
    b_make.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Aggregate {
            kind: AggregateKind::Enum {
                enum_id: opt_id,
                tag: 1,
            },
            operands: vec![Operand::copy_local(LocalId::new(1))],
        },
        Span::DUMMY,
    );
    b_make.ret(Span::DUMMY);
    let make_fid = m.add_function(b_make.finish());

    // finch_main: calls make_some(42), switches on Discriminant, extracts VariantPayload(1, 0), prints 42.
    let mut b_main = MirBuilder::new_function(
        FuncId::new(1),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b_main.func_mut().is_cancellable = false;
    let opt = b_main.new_local(
        MirType::Enum(opt_id),
        false,
        Some("opt".into()),
        Span::DUMMY,
    );
    let tag = b_main.new_temp(MirType::u32(), Some("tag".into()), Span::DUMMY);
    let unpacked = b_main.new_temp(MirType::i64(), Some("unpacked".into()), Span::DUMMY);

    let bb1 = b_main.new_block();
    let bb_some = b_main.new_block();
    let bb_none = b_main.new_block();
    let bb_done = b_main.new_block();

    b_main.call(
        MirCallee::Direct(make_fid),
        vec![Operand::const_i64(42)],
        Some(Place::local(opt)),
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb1);
    b_main.assign(tag, Rvalue::Discriminant(Place::local(opt)), Span::DUMMY);
    b_main.switch_int(
        Operand::move_local(tag),
        vec![(1, bb_some)],
        bb_none,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb_some);
    b_main.assign(
        unpacked,
        Rvalue::Use(Operand::Copy(Place::local(opt).variant_payload(1, 0))),
        Span::DUMMY,
    );
    b_main.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(unpacked)],
        None,
        bb_done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb_none);
    b_main.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::const_i64(-1)],
        None,
        bb_done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b_main.switch_to_block(bb_done);
    b_main.ret(Span::DUMMY);

    let main_id = m.add_function(b_main.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::DirectMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "42\n");
}

#[test]
fn linker_missing_runtime_library_and_undefined_symbol_diagnostics() {
    let dir = TempDir::new().unwrap();
    let out_bin = dir.path().join("should_not_exist");
    let missing_rt = dir.path().join("nonexistent_libfinch_rt.a");

    let mut m = MirModule::new("missing_rt_test");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;
    let bb1 = b.new_block();
    b.call(
        MirCallee::foreign("undefined_foreign_symbol_xyz_42"),
        vec![],
        None,
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb1);
    b.ret(Span::DUMMY);
    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);

    let opts = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::DirectMain);
    let compiled = compile_module(&m, &opts).unwrap();

    // 1. Missing runtime library produces clean `MissingRuntimeLibrary` diagnostic and no output binary.
    let err = link_executable(
        &compiled,
        &LinkOptions::new(SupportedTarget::host().unwrap(), &out_bin).with_runtime_lib(&missing_rt),
        dir.path(),
    )
    .expect_err("missing runtime library must error");
    assert!(matches!(err, LinkError::MissingRuntimeLibrary { .. }));
    assert!(err.to_string().contains("missing Finch runtime library"));
    assert!(
        !out_bin.exists(),
        "output executable must not be created on error"
    );

    // 2. Undefined symbol during linking produces `LinkerFailed` and leaves output untouched.
    let mock_rt = build_mock_runtime_archive(dir.path());
    let err2 = link_executable(
        &compiled,
        &LinkOptions::new(SupportedTarget::host().unwrap(), &out_bin).with_runtime_lib(&mock_rt),
        dir.path(),
    )
    .expect_err("undefined foreign symbol must fail linking");
    assert!(matches!(err2, LinkError::LinkerFailed { .. }));
    let message = err2.to_string();
    assert!(
        message.contains("undefined_foreign_symbol_xyz_42"),
        "expected missing symbol name in linker error: {message}"
    );
    assert!(
        !out_bin.exists(),
        "output executable must not be created on linker failure"
    );
}

#[test]
fn invalid_mir_is_rejected_before_object_emission() {
    let mut m = MirModule::new("bad_mir");
    // Unterminated block `bb0` -> MIR verifier must reject before codegen.
    let b = MirBuilder::new_function(FuncId::new(0), "broken", vec![], MirType::Void, Span::DUMMY);
    m.add_function(b.finish());

    let err = compile_module(&m, &CodegenOptions::host().unwrap())
        .expect_err("invalid MIR must fail verification");
    assert!(
        matches!(err, finch_codegen::CodegenError::MirVerification(_)),
        "{err}"
    );
    assert!(err.to_string().contains("MIR verification failed"));
}

#[test]
fn native_links_extra_foreign_static_archive() {
    // Tests `LinkOptions::with_extra_lib` (same path used for Rust FFI wrapper `.a` archives).
    let dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(dir.path());

    let ffi_c = dir.path().join("stats_wrapper.c");
    let ffi_o = dir.path().join("stats_wrapper.o");
    let ffi_a = dir.path().join("libstats_wrapper.a");
    fs::write(
        &ffi_c,
        r#"#include <stdint.h>
int64_t stats_add_twice(int64_t a, int64_t b) { return a + b * 2; }
void stats_pair(int64_t *out, int64_t total) {
    out[0] = total - 1;
    out[1] = total;
}
"#,
    )
    .unwrap();
    assert!(
        Command::new("cc")
            .args(["-O2", "-c"])
            .arg(&ffi_c)
            .arg("-o")
            .arg(&ffi_o)
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("ar")
            .args(["rcs"])
            .arg(&ffi_a)
            .arg(&ffi_o)
            .status()
            .unwrap()
            .success()
    );

    let mut m = MirModule::new("ffi_link_test");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;
    let res = b.new_temp(MirType::i64(), None, Span::DUMMY);
    let bb1 = b.new_block();
    let bb2 = b.new_block();
    b.call(
        MirCallee::foreign("stats_add_twice"),
        vec![Operand::const_i64(2), Operand::const_i64(20)],
        Some(Place::local(res)),
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb1);
    // Void occupies no ABI slot. The actual parameters are the result
    // pointer and the total, even though MIR also has two operands.
    let pair = b.new_temp(
        MirType::Tuple(vec![MirType::i64(), MirType::i64()]),
        None,
        Span::DUMMY,
    );
    let paired = b.new_block();
    b.call(
        MirCallee::foreign("stats_pair"),
        vec![Operand::const_void(), Operand::move_local(res)],
        Some(Place::local(pair)),
        paired,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(paired);
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::Copy(Place::local(pair).field(1))],
        None,
        bb2,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb2);
    b.ret(Span::DUMMY);
    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);

    let opts = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::RuntimeMain);
    let compiled = compile_module(&m, &opts).unwrap();
    let destination = dir.path().join("output");
    let bin = destination.join("ffi_prog");
    let link = LinkOptions::new(opts.target, &bin)
        .with_runtime_lib(&mock_rt)
        .with_extra_lib(&ffi_a);

    // A successful linker followed by a failed installation must leave
    // the original destination untouched.
    fs::create_dir_all(&bin).unwrap();
    let error = link_executable(&compiled, &link, dir.path()).unwrap_err();
    assert!(matches!(
        error,
        LinkError::Io {
            action: "install linked executable",
            ..
        }
    ));
    assert!(bin.is_dir());
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);
    fs::remove_dir(&bin).unwrap();
    fs::write(&bin, b"old executable").unwrap();
    link_executable(&compiled, &link, dir.path()).unwrap();
    assert_eq!(fs::read_dir(&destination).unwrap().count(), 1);

    let out = Command::new(&bin).output().unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout), "42\n");
}

#[test]
fn native_checked_unary_neg_overflow_traps() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    let mut m = MirModule::new("neg_trap");
    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;
    let x = b.new_temp(MirType::i64(), None, Span::DUMMY);
    let y = b.new_temp(MirType::i64(), None, Span::DUMMY);
    b.assign(x, Rvalue::Use(Operand::const_i64(i64::MIN)), Span::DUMMY);
    b.assign(
        y,
        Rvalue::UnaryOp {
            op: UnaryOp::Neg,
            operand: Operand::move_local(x),
        },
        Span::DUMMY,
    );
    let bb1 = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(y)],
        None,
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb1);
    b.ret(Span::DUMMY);
    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);

    let (code, _, _) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::DirectMain),
        &mock_rt,
    );
    assert_ne!(code, Some(0), "checked -i64::MIN must trap");
}

#[test]
fn native_weak_is_unique_box_existential_and_multi_way_switch() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    let mut m = MirModule::new("weak_unique_existential");
    let item_cid = m.add_class(
        "Item",
        vec![FieldDef::immutable("val", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::User,
        Span::DUMMY,
    );
    let opt_item = m.add_enum(
        "Optional<Item>",
        vec![
            EnumVariantDef::new(0, "none", vec![]),
            EnumVariantDef::new(1, "some", vec![MirType::Class(item_cid)]),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    m.set_enum_shape(opt_item, EnumShape::Optional);
    let holder_cid = m.add_class(
        "WeakHolder",
        vec![FieldDef::weak("ref_item", MirType::Enum(opt_item))],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let mut b_noop = MirBuilder::new_function(
        FuncId::new(0),
        "item_tag",
        vec![(Some("x".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b_noop.func_mut().is_cancellable = false;
    b_noop.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b_noop.ret(Span::DUMMY);
    let tag_fid = m.add_function(b_noop.finish());
    let wt_id = m.add_witness_table(
        "witness$Int$Tagged",
        TraitId::new(9),
        MirType::i64(),
        vec![tag_fid],
        TypeFlags::SHAREABLE,
    );

    let mut b = MirBuilder::new_function(
        FuncId::new(1),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;

    let item = b.new_local(
        MirType::Class(item_cid),
        false,
        Some("item".into()),
        Span::DUMMY,
    );
    let holder = b.new_local(
        MirType::Class(holder_cid),
        false,
        Some("holder".into()),
        Span::DUMMY,
    );
    let uniq = b.new_temp(MirType::Bool, Some("uniq".into()), Span::DUMMY);
    let loaded = b.new_local(
        MirType::Enum(opt_item),
        false,
        Some("loaded".into()),
        Span::DUMMY,
    );
    let loaded_tag = b.new_temp(MirType::u32(), Some("tag".into()), Span::DUMMY);
    let exist = b.new_local(
        MirType::Existential {
            traits: vec![TraitId::new(9)],
            is_send: true,
        },
        false,
        Some("exist".into()),
        Span::DUMMY,
    );

    b.assign(
        item,
        Rvalue::AllocClass {
            class_id: item_cid,
            fields: vec![Operand::const_i64(42)],
        },
        Span::DUMMY,
    );
    b.assign(uniq, Rvalue::IsUnique(Place::local(item)), Span::DUMMY);
    b.assign(
        holder,
        Rvalue::AllocClass {
            class_id: holder_cid,
            fields: vec![Operand::Const(MirConst::NullPtr)],
        },
        Span::DUMMY,
    );
    // WeakStore item into holder.ref_item
    b.emit(
        finch_mir::StatementKind::WeakStore {
            dest: Place::local(holder).class_field(0),
            value: Operand::copy_local(item),
        },
        Span::DUMMY,
    );
    // WeakLoad -> Optional<Item>::some(item) (retains item!)
    b.assign(
        loaded,
        Rvalue::WeakLoad(Place::local(holder).class_field(0)),
        Span::DUMMY,
    );
    b.assign(
        loaded_tag,
        Rvalue::Discriminant(Place::local(loaded)),
        Span::DUMMY,
    );
    b.emit(
        finch_mir::StatementKind::WeakClear(Place::local(holder).class_field(0)),
        Span::DUMMY,
    );
    b.assign(
        exist,
        Rvalue::BoxExistential {
            operand: Operand::const_i64(77),
            witness: wt_id,
        },
        Span::DUMMY,
    );
    b.make_shared(exist, Span::DUMMY);
    b.rc_dec(exist, false, Span::DUMMY);
    b.rc_dec(loaded, false, Span::DUMMY);
    b.rc_dec(holder, false, Span::DUMMY);
    b.rc_dec(item, false, Span::DUMMY);

    let bb1 = b.new_block();
    let bb2 = b.new_block();
    let bb3 = b.new_block();
    let bb4 = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_BOOL),
        vec![Operand::move_local(uniq)],
        None,
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb1);
    let tag64 = b.new_temp(MirType::i64(), None, Span::DUMMY);
    b.assign(
        tag64,
        Rvalue::UnaryOp {
            op: UnaryOp::IntCast {
                to_bits: 64,
                to_signed: false,
            },
            operand: Operand::move_local(loaded_tag),
        },
        Span::DUMMY,
    );
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(tag64)],
        None,
        bb2,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb2);
    b.set_cancel_mask(true, Span::DUMMY);
    b.set_cancel_mask(false, Span::DUMMY);
    b.flush_suspects(Span::DUMMY);
    b.call(
        MirCallee::foreign("rt_print_live_allocs"),
        vec![],
        None,
        bb3,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb3);
    b.goto(bb4, Span::DUMMY);
    b.switch_to_block(bb4);
    b.ret(Span::DUMMY);

    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "true\n1\nlive=0\n");
}

#[test]
fn native_alloc_class_initializes_optional_weak_var_from_some() {
    // Regression test for Bug #1: `AllocClass` initializing a `weak var` field
    // with `Optional<Class>::some(target)` must invoke `rt_weak_store` so `WeakLoad`
    // upgrades back to `.some(target)` instead of `nil`.
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    let mut m = MirModule::new("alloc_class_weak_some");
    let target_cid = m.add_class(
        "Target",
        vec![FieldDef::immutable("secret", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::User,
        Span::DUMMY,
    );
    let opt_target = m.add_enum(
        "Optional<Target>",
        vec![
            EnumVariantDef::new(0, "none", vec![]),
            EnumVariantDef::new(1, "some", vec![MirType::Class(target_cid)]),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    m.set_enum_shape(opt_target, EnumShape::Optional);
    let holder_cid = m.add_class(
        "Holder",
        vec![FieldDef::weak("weak_ref", MirType::Enum(opt_target))],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;

    let target = b.new_local(
        MirType::Class(target_cid),
        false,
        Some("target".into()),
        Span::DUMMY,
    );
    let opt_init = b.new_local(
        MirType::Enum(opt_target),
        false,
        Some("opt_init".into()),
        Span::DUMMY,
    );
    let holder = b.new_local(
        MirType::Class(holder_cid),
        false,
        Some("holder".into()),
        Span::DUMMY,
    );
    let loaded = b.new_local(
        MirType::Enum(opt_target),
        false,
        Some("loaded".into()),
        Span::DUMMY,
    );
    let tag = b.new_temp(MirType::u32(), Some("tag".into()), Span::DUMMY);
    let secret = b.new_temp(MirType::i64(), Some("secret".into()), Span::DUMMY);

    let bb_some = b.new_block();
    let bb_none = b.new_block();
    let bb_after_print = b.new_block();
    let bb_done = b.new_block();

    b.assign(
        target,
        Rvalue::AllocClass {
            class_id: target_cid,
            fields: vec![Operand::const_i64(42)],
        },
        Span::DUMMY,
    );
    b.rc_inc(target, Span::DUMMY);
    b.assign(
        opt_init,
        Rvalue::Aggregate {
            kind: AggregateKind::Enum {
                enum_id: opt_target,
                tag: 1,
            },
            operands: vec![Operand::copy_local(target)],
        },
        Span::DUMMY,
    );
    // Construct `Holder` passing `Optional<Target>::some(target)` directly into `AllocClass`!
    b.assign(
        holder,
        Rvalue::AllocClass {
            class_id: holder_cid,
            fields: vec![Operand::copy_local(opt_init)],
        },
        Span::DUMMY,
    );
    b.rc_dec(opt_init, false, Span::DUMMY);

    // Upgrade weak field via `WeakLoad` and assert it yields `.some(target)` with `secret == 42`.
    b.assign(
        loaded,
        Rvalue::WeakLoad(Place::local(holder).class_field(0)),
        Span::DUMMY,
    );
    b.assign(tag, Rvalue::Discriminant(Place::local(loaded)), Span::DUMMY);
    b.switch_int(
        Operand::move_local(tag),
        vec![(1, bb_some)],
        bb_none,
        Span::DUMMY,
    );

    b.switch_to_block(bb_some);
    b.assign(
        secret,
        Rvalue::Use(Operand::Copy(
            Place::local(loaded).variant_payload(1, 0).class_field(0),
        )),
        Span::DUMMY,
    );
    b.rc_dec(loaded, false, Span::DUMMY);
    b.rc_dec(holder, false, Span::DUMMY);
    b.rc_dec(target, false, Span::DUMMY);
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(secret)],
        None,
        bb_after_print,
        None,
        None,
        false,
        Span::DUMMY,
    );

    b.switch_to_block(bb_none);
    b.rc_dec(loaded, false, Span::DUMMY);
    b.rc_dec(holder, false, Span::DUMMY);
    b.rc_dec(target, false, Span::DUMMY);
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::const_i64(-1)],
        None,
        bb_after_print,
        None,
        None,
        false,
        Span::DUMMY,
    );

    b.switch_to_block(bb_after_print);
    b.call(
        MirCallee::foreign("rt_print_live_allocs"),
        vec![],
        None,
        bb_done,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb_done);
    b.ret(Span::DUMMY);

    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "42\nlive=0\n");
}

#[test]
fn native_switch_int_matches_negative_signed_arms() {
    // Regression test for Bug #2: multi-arm `SwitchInt` with negative signed arm values
    // (`-2`, `-1`, `0`, `1`) on both `Int` (`I64`) and `Int8` (`I8`).
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    let mut m = MirModule::new("neg_switch");

    // classify64(x: Int) -> Int: -2 => 10, -1 => 20, 0 => 30, 1 => 40, _ => 99
    let mut b64 = MirBuilder::new_function(
        FuncId::new(0),
        "classify64",
        vec![(Some("x".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b64.func_mut().is_cancellable = false;
    let bb_m2 = b64.new_block();
    let bb_m1 = b64.new_block();
    let bb_0 = b64.new_block();
    let bb_1 = b64.new_block();
    let bb_other = b64.new_block();
    b64.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(-2, bb_m2), (-1, bb_m1), (0, bb_0), (1, bb_1)],
        bb_other,
        Span::DUMMY,
    );
    for (bb, val) in [
        (bb_m2, 10),
        (bb_m1, 20),
        (bb_0, 30),
        (bb_1, 40),
        (bb_other, 99),
    ] {
        b64.switch_to_block(bb);
        b64.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_i64(val)),
            Span::DUMMY,
        );
        b64.ret(Span::DUMMY);
    }
    let f64_id = m.add_function(b64.finish());

    // classify8(x: Int8) -> Int: -2 => 100, -1 => 200, 0 => 300, 1 => 400, _ => 999
    let mut b8 = MirBuilder::new_function(
        FuncId::new(1),
        "classify8",
        vec![(Some("x".into()), MirType::i8(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b8.func_mut().is_cancellable = false;
    let bb8_m2 = b8.new_block();
    let bb8_m1 = b8.new_block();
    let bb8_0 = b8.new_block();
    let bb8_1 = b8.new_block();
    let bb8_other = b8.new_block();
    b8.switch_int(
        Operand::copy_local(LocalId::new(1)),
        vec![(-2, bb8_m2), (-1, bb8_m1), (0, bb8_0), (1, bb8_1)],
        bb8_other,
        Span::DUMMY,
    );
    for (bb, val) in [
        (bb8_m2, 100),
        (bb8_m1, 200),
        (bb8_0, 300),
        (bb8_1, 400),
        (bb8_other, 999),
    ] {
        b8.switch_to_block(bb);
        b8.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::const_i64(val)),
            Span::DUMMY,
        );
        b8.ret(Span::DUMMY);
    }
    let f8_id = m.add_function(b8.finish());

    let mut bm = MirBuilder::new_function(
        FuncId::new(2),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    bm.func_mut().is_cancellable = false;
    let tmp = bm.new_temp(MirType::i64(), None, Span::DUMMY);

    let inputs64 = [-2i64, -1, 0, 1, 5];
    for &inp in &inputs64 {
        let bb_p = bm.new_block();
        let bb_next = bm.new_block();
        bm.call(
            MirCallee::Direct(f64_id),
            vec![Operand::const_i64(inp)],
            Some(Place::local(tmp)),
            bb_p,
            None,
            None,
            false,
            Span::DUMMY,
        );
        bm.switch_to_block(bb_p);
        bm.call(
            MirCallee::runtime(symbols::RT_PRINT_I64),
            vec![Operand::copy_local(tmp)],
            None,
            bb_next,
            None,
            None,
            false,
            Span::DUMMY,
        );
        bm.switch_to_block(bb_next);
    }

    let inputs8 = [-2i128, -1, 0, 1, -128];
    for &inp in &inputs8 {
        let bb_p = bm.new_block();
        let bb_next = bm.new_block();
        bm.call(
            MirCallee::Direct(f8_id),
            vec![Operand::Const(MirConst::Int {
                value: inp,
                bits: 8,
                signed: true,
            })],
            Some(Place::local(tmp)),
            bb_p,
            None,
            None,
            false,
            Span::DUMMY,
        );
        bm.switch_to_block(bb_p);
        bm.call(
            MirCallee::runtime(symbols::RT_PRINT_I64),
            vec![Operand::copy_local(tmp)],
            None,
            bb_next,
            None,
            None,
            false,
            Span::DUMMY,
        );
        bm.switch_to_block(bb_next);
    }
    bm.ret(Span::DUMMY);

    let main_id = m.add_function(bm.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::DirectMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "10\n20\n30\n40\n99\n100\n200\n300\n400\n999\n");
}

#[test]
fn native_projected_array_index_write_preserves_owner_and_updates_field() {
    // Regression test for Bug #3: writing `obj->items[1] = 42` through a `ClassField -> Index`
    // projection must write the CoW-cloned `new_handle` from `rt_array_set` back into
    // `obj->items` (NOT overwrite `obj` itself!), preserving `obj.id == 999` and `live=0`.
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());

    let mut m = MirModule::new("projected_array_write");
    let bag_cid = m.add_class(
        "Bag",
        vec![
            FieldDef::immutable("id", MirType::i64()),
            FieldDef::mutable("items", MirType::array(MirType::i64())),
        ],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    let mut b = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    b.func_mut().is_cancellable = false;

    let init_arr = b.new_local(
        MirType::array(MirType::i64()),
        false,
        Some("init_arr".into()),
        Span::DUMMY,
    );
    let bag = b.new_local(
        MirType::Class(bag_cid),
        false,
        Some("bag".into()),
        Span::DUMMY,
    );
    let idx1 = b.new_temp(MirType::i64(), Some("idx1".into()), Span::DUMMY);
    let id_read = b.new_temp(MirType::i64(), Some("id_read".into()), Span::DUMMY);
    let elem_read = b.new_temp(MirType::i64(), Some("elem_read".into()), Span::DUMMY);

    b.assign(
        init_arr,
        Rvalue::Aggregate {
            kind: AggregateKind::Array(MirType::i64()),
            operands: vec![Operand::const_i64(10), Operand::const_i64(20)],
        },
        Span::DUMMY,
    );
    b.assign(
        bag,
        Rvalue::AllocClass {
            class_id: bag_cid,
            fields: vec![Operand::const_i64(999), Operand::move_local(init_arr)],
        },
        Span::DUMMY,
    );
    b.assign(idx1, Rvalue::Use(Operand::const_i64(1)), Span::DUMMY);

    // Mutate `bag->items[1] = 42`! `rt_array_set` clones and frees the old buffer, returning a new pointer.
    b.assign(
        Place::local(bag).class_field(1).index(idx1),
        Rvalue::Use(Operand::const_i64(42)),
        Span::DUMMY,
    );

    // Verify `bag->id` is still 999 AND `bag->items[1]` is now 42!
    b.assign(
        id_read,
        Rvalue::Use(Operand::Copy(Place::local(bag).class_field(0))),
        Span::DUMMY,
    );
    b.assign(
        elem_read,
        Rvalue::Use(Operand::Copy(Place::local(bag).class_field(1).index(idx1))),
        Span::DUMMY,
    );
    b.rc_dec(bag, false, Span::DUMMY);

    let bb1 = b.new_block();
    let bb2 = b.new_block();
    let bb3 = b.new_block();
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(id_read)],
        None,
        bb1,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb1);
    b.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(elem_read)],
        None,
        bb2,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb2);
    b.call(
        MirCallee::foreign("rt_print_live_allocs"),
        vec![],
        None,
        bb3,
        None,
        None,
        false,
        Span::DUMMY,
    );
    b.switch_to_block(bb3);
    b.ret(Span::DUMMY);

    let main_id = m.add_function(b.finish());
    m.entry_fn = Some(main_id);

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "999\n42\nlive=0\n");
}

/// A function that holds cancellation back has no exit for one. If a call
/// reports it anyway, the program stops with a message and no bare trap.
#[test]
fn a_cancellation_in_code_that_holds_it_back_stops_with_a_message() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());
    let mut m = MirModule::new("held_cancel");
    let mut leaf = MirBuilder::new_function(
        FuncId::new(0),
        "cancelled",
        vec![],
        MirType::Bool,
        Span::DUMMY,
    );
    leaf.func_mut().is_cancellable = true;
    leaf.propagate_cancel(Span::DUMMY);
    let leaf = m.add_function(leaf.finish());

    let mut main = MirBuilder::new_function(
        FuncId::new(1),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    main.func_mut().is_cancellable = false;
    let out = main.new_temp(MirType::Bool, None, Span::DUMMY);
    let next = main.new_block();
    main.call(
        MirCallee::Direct(leaf),
        vec![],
        Some(Place::local(out)),
        next,
        None,
        None,
        false,
        Span::DUMMY,
    );
    main.switch_to_block(next);
    main.ret(Span::DUMMY);
    let main = m.add_function(main.finish());
    m.entry_fn = Some(main);

    for outcomes in [OutcomeAllocation::StackSlot, OutcomeAllocation::Heap] {
        let options = CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain)
            .with_outcome_allocation(outcomes);
        let (code, _, stderr) = compile_link_and_run(&m, options, &mock_rt);
        assert_eq!((code, stderr.as_str()), (Some(9), "held cancel\n"));
    }
}

/// The first read of a `par let` binding follows the same rule as a call.
#[test]
fn a_cancelled_join_in_code_that_holds_it_back_stops_with_a_message() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());
    let mut m = MirModule::new("held_join");
    let mut main = MirBuilder::new_function(
        FuncId::new(0),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    main.func_mut().is_cancellable = false;
    let next = main.new_block();
    main.call(
        MirCallee::runtime(symbols::RT_TASK_JOIN),
        vec![Operand::const_i64(0)],
        None,
        next,
        None,
        None,
        false,
        Span::DUMMY,
    );
    main.switch_to_block(next);
    main.ret(Span::DUMMY);
    let main = m.add_function(main.finish());
    m.entry_fn = Some(main);

    let options = CodegenOptions::host()
        .unwrap()
        .with_entry_mode(EntryMode::RuntimeMain);
    let (code, _, stderr) = compile_link_and_run(&m, options, &mock_rt);
    assert_eq!((code, stderr.as_str()), (Some(9), "held cancel\n"));
}

#[test]
fn native_reused_outcomes_large_struct_memmove_and_four_variant_arc_enum_switch() {
    let rt_dir = TempDir::new().unwrap();
    let mock_rt = build_mock_runtime_archive(rt_dir.path());
    let mut m = MirModule::new("wave3c_native");

    // 200-byte struct (`20 * 8 = 160 > 128`) passed by address and returned via ThreeExit outcome
    // alongside smaller ThreeExit calls to prove growing `call_result` never clobbers live locals!
    let big_sid = m.add_struct(
        "Big160",
        (0..20)
            .map(|i| FieldDef::immutable(format!("f{i}"), MirType::i64()))
            .collect(),
        true,
        false,
        false,
        Span::DUMMY,
    );

    // 4-ARC-variant enum owned by `Holder` to exercise `Switch` in `emit_walk_arc_value` natively.
    let item_cid = m.add_class(
        "Item",
        vec![FieldDef::immutable("n", MirType::i64())],
        false,
        false,
        false,
        true,
        ClassKind::User,
        Span::DUMMY,
    );
    let quad_eid = m.add_enum(
        "Quad",
        vec![
            EnumVariantDef::new(0, "v0", vec![MirType::Class(item_cid)]),
            EnumVariantDef::new(1, "v1", vec![MirType::Class(item_cid)]),
            EnumVariantDef::new(2, "v2", vec![MirType::Class(item_cid)]),
            EnumVariantDef::new(3, "v3", vec![MirType::Class(item_cid)]),
        ],
        false,
        false,
        false,
        Span::DUMMY,
    );
    let holder_cid = m.add_class(
        "Holder",
        vec![FieldDef::immutable("q", MirType::Enum(quad_eid))],
        false,
        false,
        false,
        false,
        ClassKind::User,
        Span::DUMMY,
    );

    // Callee 1 (small ThreeExit): `small_inc(x: Int) -> Int`
    let mut b_small = MirBuilder::new_function(
        FuncId::new(0),
        "small_inc",
        vec![(Some("x".into()), MirType::i64(), Span::DUMMY)],
        MirType::i64(),
        Span::DUMMY,
    );
    b_small.func_mut().is_cancellable = true;
    b_small.assign(
        LocalId::RETURN_PLACE,
        Rvalue::BinaryOp {
            op: BinaryOp::Add,
            lhs: Operand::copy_local(LocalId::new(1)),
            rhs: Operand::const_i64(7),
        },
        Span::DUMMY,
    );
    b_small.ret(Span::DUMMY);
    let small_fid = m.add_function(b_small.finish());

    // Callee 2 (160-byte ThreeExit): `echo_big(b: Big160) -> Big160`
    let mut b_big = MirBuilder::new_function(
        FuncId::new(1),
        "echo_big",
        vec![(Some("b".into()), MirType::Struct(big_sid), Span::DUMMY)],
        MirType::Struct(big_sid),
        Span::DUMMY,
    );
    b_big.func_mut().is_cancellable = true;
    b_big.assign(
        LocalId::RETURN_PLACE,
        Rvalue::Use(Operand::copy_local(LocalId::new(1))),
        Span::DUMMY,
    );
    b_big.ret(Span::DUMMY);
    let big_fid = m.add_function(b_big.finish());

    // `finch_main`:
    //   big1 = Big160(100, 101, ..., 119)
    //   a = small_inc(35)         // 42 (uses shared outcome slot at size 16+8)
    //   big2 = echo_big(big1)     // grows shared outcome slot to 16+160; copies via memmove
    //   b = small_inc(a)          // 49 (reuses grown shared outcome slot without touching big1/big2!)
    //   allocate & drop Holder(Quad::v2(Item(500))) -> live_allocs returns to 0!
    let mut bm = MirBuilder::new_function(
        FuncId::new(2),
        "finch_main",
        vec![],
        MirType::Void,
        Span::DUMMY,
    );
    bm.func_mut().is_cancellable = true;
    let big1 = bm.new_local(MirType::Struct(big_sid), false, None, Span::DUMMY);
    let big2 = bm.new_local(MirType::Struct(big_sid), false, None, Span::DUMMY);
    let a = bm.new_temp(MirType::i64(), None, Span::DUMMY);
    let b = bm.new_temp(MirType::i64(), None, Span::DUMMY);
    let f0 = bm.new_temp(MirType::i64(), None, Span::DUMMY);
    let f19 = bm.new_temp(MirType::i64(), None, Span::DUMMY);
    let item = bm.new_local(MirType::Class(item_cid), false, None, Span::DUMMY);
    let quad = bm.new_local(MirType::Enum(quad_eid), false, None, Span::DUMMY);
    let holder = bm.new_local(MirType::Class(holder_cid), false, None, Span::DUMMY);

    bm.assign(
        big1,
        Rvalue::Aggregate {
            kind: AggregateKind::Struct(big_sid),
            operands: (0..20).map(|i| Operand::const_i64(100 + i)).collect(),
        },
        Span::DUMMY,
    );
    let [bb1, bb2, bb3, bb4, bb5, bb6, bb7, bb_cancel] = [(); 8].map(|()| bm.new_block());
    bm.call(
        MirCallee::Direct(small_fid),
        vec![Operand::const_i64(35)],
        Some(Place::local(a)),
        bb1,
        None,
        Some(bb_cancel),
        false,
        Span::DUMMY,
    );
    bm.switch_to_block(bb1);
    bm.call(
        MirCallee::Direct(big_fid),
        vec![Operand::copy_local(big1)],
        Some(Place::local(big2)),
        bb2,
        None,
        Some(bb_cancel),
        false,
        Span::DUMMY,
    );
    bm.switch_to_block(bb2);
    bm.call(
        MirCallee::Direct(small_fid),
        vec![Operand::move_local(a)],
        Some(Place::local(b)),
        bb3,
        None,
        Some(bb_cancel),
        false,
        Span::DUMMY,
    );
    bm.switch_to_block(bb3);
    bm.assign(
        f0,
        Rvalue::Use(Operand::Copy(Place::local(big1).field(0))),
        Span::DUMMY,
    );
    bm.assign(
        f19,
        Rvalue::Use(Operand::Copy(Place::local(big2).field(19))),
        Span::DUMMY,
    );

    bm.assign(
        item,
        Rvalue::AllocClass {
            class_id: item_cid,
            fields: vec![Operand::const_i64(500)],
        },
        Span::DUMMY,
    );
    bm.assign(
        quad,
        Rvalue::Aggregate {
            kind: AggregateKind::Enum {
                enum_id: quad_eid,
                tag: 2,
            },
            operands: vec![Operand::move_local(item)],
        },
        Span::DUMMY,
    );
    bm.assign(
        holder,
        Rvalue::AllocClass {
            class_id: holder_cid,
            fields: vec![Operand::move_local(quad)],
        },
        Span::DUMMY,
    );
    bm.rc_dec(holder, false, Span::DUMMY);

    bm.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(b)],
        None,
        bb4,
        None,
        None,
        false,
        Span::DUMMY,
    );
    bm.switch_to_block(bb4);
    bm.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(f0)],
        None,
        bb5,
        None,
        None,
        false,
        Span::DUMMY,
    );
    bm.switch_to_block(bb5);
    bm.call(
        MirCallee::runtime(symbols::RT_PRINT_I64),
        vec![Operand::move_local(f19)],
        None,
        bb6,
        None,
        None,
        false,
        Span::DUMMY,
    );
    bm.switch_to_block(bb6);
    bm.call(
        MirCallee::foreign("rt_print_live_allocs"),
        vec![],
        None,
        bb7,
        None,
        None,
        false,
        Span::DUMMY,
    );
    bm.switch_to_block(bb7);
    bm.ret(Span::DUMMY);

    bm.switch_to_block(bb_cancel);
    bm.propagate_cancel(Span::DUMMY);

    m.entry_fn = Some(m.add_function(bm.finish()));

    let (code, stdout, stderr) = compile_link_and_run(
        &m,
        CodegenOptions::host()
            .unwrap()
            .with_entry_mode(EntryMode::RuntimeMain),
        &mock_rt,
    );
    assert_eq!(code, Some(0), "stderr: {stderr}");
    assert_eq!(stdout, "49\n100\n119\nlive=0\n");
}
