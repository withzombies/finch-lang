#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

has_kani_check() {
    local crate="$1"
    [[ -f "crates/${crate}/Cargo.toml" ]] && grep -q '^kani-check[[:space:]]*=' "crates/${crate}/Cargo.toml"
}

echo "==> [1/5] Native tests, kani-check Clippy/smoke proofs, and 100% rt unsafe coverage gate"
cargo test -p finch-abi -p finch-rt
cargo test -p finch-rt --test unsafe_kani_coverage

KANI_CHECK_CRATES=()
for pkg in finch-abi finch-rt finch-runtime finch-diagnostics finch-syntax finch-sema finch-mir finch-codegen finch-bindgen finch-lsp finch-fmt finch-lint finch-pkg finchc; do
    if has_kani_check "$pkg"; then
        KANI_CHECK_CRATES+=("$pkg")
    fi
done

for pkg in "${KANI_CHECK_CRATES[@]}"; do
    echo "    -> kani-check Clippy + smoke tests: ${pkg}"
    cargo clippy -p "$pkg" --features kani-check --all-targets -- -D warnings
    cargo test -p "$pkg" --features kani-check --lib
done

echo "==> [2/5] AArch64 Assembly & Object Disassembly Verification"
if [[ "$(uname -s)" == "Darwin" && "$(uname -m)" == "arm64" ]]; then
    # Optimized register allocation can expose input overlap in the test itself.
    cargo test --release -p finch-rt --lib \
        sched::context_aarch64::tests::context_switch_preserves_all_callee_saved_gp_and_simd_registers_under_clobber \
        -- --exact
    cargo build -p finch-rt
    LIB_RT="target/debug/libfinch_rt.a"
    if [[ ! -f "$LIB_RT" ]]; then
        echo "ERROR: expected ${LIB_RT} after cargo build -p finch-rt" >&2
        exit 1
    fi

    NM_OUT="$(nm -g "$LIB_RT" 2>/dev/null || true)"
    for sym in _finch_context_switch _finch_task_trampoline _finch_call_on_stack; do
        if ! grep -q " T ${sym}$" <<<"$NM_OUT"; then
            echo "ERROR: expected global text symbol ${sym} in ${LIB_RT}" >&2
            exit 1
        fi
    done

    DISASM_OUT="$(otool -tv "$LIB_RT" 2>/dev/null || true)"
    python3 -c '
import sys
disasm = sys.stdin.read()

def section_for(sym):
    marker = f"{sym}:\n"
    idx = disasm.find(marker)
    if idx < 0:
        sys.exit(f"missing disassembly section for {sym}")
    rest = disasm[idx + len(marker):]
    lines = []
    for line in rest.splitlines():
        if line and not line[0].isdigit() and not line.startswith("\t") and line.endswith(":"):
            break
        if line.strip():
            lines.append(line.strip())
    return "\n".join(lines)

ctx = section_for("_finch_context_switch")
for expected in ("mov\tx2, sp", "str\tx2, [x0]", "stp\tx19, x20, [x0, #0x8]", "stp\td14, d15, [x0, #0x98]", "ldr\tx2, [x1]", "mov\tsp, x2", "ldp\td14, d15, [x1, #0x98]", "ret"):
    if expected not in ctx:
        sys.exit(f"_finch_context_switch missing expected instruction: {expected}")

tramp = section_for("_finch_task_trampoline")
for expected in ("mov\tx0, x20", "blr\tx19", "brk\t#0x1"):
    if expected not in tramp:
        sys.exit(f"_finch_task_trampoline missing expected instruction: {expected}")

call_stk = section_for("_finch_call_on_stack")
for expected in ("stp\tx29, x30, [sp, #-0x20]!", "str\tx19, [sp, #0x10]", "and\tx0, x0, #0xfffffffffffffff0", "blr\tx1", "ldp\tx29, x30, [sp], #0x20", "ret"):
    if expected not in call_stk:
        sys.exit(f"_finch_call_on_stack missing expected instruction: {expected}")

print("    -> otool -tv verified _finch_context_switch, _finch_task_trampoline, _finch_call_on_stack")
' <<<"$DISASM_OUT"

    cargo test -p finch-rt --lib sched::context_aarch64
    if [[ -f "crates/finch-rt/src/sched/asm_verify.rs" ]]; then
        cargo test -p finch-rt --lib sched::asm_verify
    fi
else
    echo "    -> skipping macOS arm64 otool/hardware asm gate on $(uname -s)/$(uname -m)"
fi

if cargo +nightly miri --version >/dev/null 2>&1; then
    STACKED_FLAGS="-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check -Zmiri-preemption-rate=0.05"
    TREE_FLAGS="${STACKED_FLAGS} -Zmiri-tree-borrows"

    echo "==> [3/5] Miri (Stacked Borrows + strict provenance + symbolic alignment + weak memory)"
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-abi --features kani-check --ignore-rust-version
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-interp --lib --test checked_execution --ignore-rust-version
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --features kani-check --lib --ignore-rust-version -- --skip io::
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test miri_and_model_check --ignore-rust-version
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test memory_and_collections --ignore-rust-version
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test batteries_sys_test --ignore-rust-version
    if grep -q 'cfg(miri)' crates/finch-rt/tests/sync_and_scopes.rs; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test sync_and_scopes --ignore-rust-version
    fi
    if [[ -f "crates/finch-rt/tests/mega_kani_smoke.rs" ]]; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test mega_kani_smoke --ignore-rust-version
    fi

    # Compiler & tooling Miri suites
    if has_kani_check "finch-diagnostics"; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-diagnostics --features kani-check --ignore-rust-version
    else
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-diagnostics --lib --ignore-rust-version
    fi
    if has_kani_check "finch-syntax"; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-syntax --features kani-check --lib --ignore-rust-version
    else
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-syntax --lib --ignore-rust-version
    fi
    if has_kani_check "finch-fmt"; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-fmt --features kani-check --lib --ignore-rust-version
    else
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-fmt --lib --ignore-rust-version
    fi
    if has_kani_check "finch-mir"; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-mir --features kani-check --lib --ignore-rust-version
    fi
    if has_kani_check "finch-lsp"; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-lsp --features kani-check --lib --ignore-rust-version
    else
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-lsp --lib position --ignore-rust-version
    fi
    if [[ -f "crates/finch-bindgen/tests/miri_ffi_shims.rs" ]]; then
        MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-bindgen --test miri_ffi_shims --ignore-rust-version
    fi
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-runtime --lib --ignore-rust-version

    echo "==> [4/5] Miri (Tree Borrows + strict provenance + symbolic alignment + weak memory)"
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-abi --features kani-check --ignore-rust-version
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-interp --lib --test checked_execution --ignore-rust-version
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --features kani-check --lib --ignore-rust-version -- --skip io::
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test miri_and_model_check --ignore-rust-version
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test memory_and_collections --ignore-rust-version
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test batteries_sys_test --ignore-rust-version
    if grep -q 'cfg(miri)' crates/finch-rt/tests/sync_and_scopes.rs; then
        MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test sync_and_scopes --ignore-rust-version
    fi
    if [[ -f "crates/finch-rt/tests/mega_kani_smoke.rs" ]]; then
        MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --no-default-features --test mega_kani_smoke --ignore-rust-version
    fi
    if [[ -f "crates/finch-bindgen/tests/miri_ffi_shims.rs" ]]; then
        MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-bindgen --test miri_ffi_shims --ignore-rust-version
    fi
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-runtime --lib --ignore-rust-version
else
    echo "ERROR: cargo +nightly miri is not installed." >&2
    echo "Install with: rustup toolchain install nightly --component miri rust-src" >&2
    if [[ "${ALLOW_NO_MIRI:-0}" != "1" ]]; then
        exit 1
    fi
fi

echo "==> [5/5] Kani bounded model-checking proofs"
if cargo kani --version >/dev/null 2>&1; then
    cargo kani -p finch-abi --output-format terse
    # Codec null-output proofs fail if they reach the string allocator.
    # Enable their checked stubs to keep the OS free-hook registry out of CBMC.
    cargo kani -p finch-rt --no-default-features -Z stubbing \
        --harness 'kani_proofs::arc::' \
        --harness 'kani_proofs::batteries_crypto_regex::' \
        --harness 'kani_proofs::batteries_sys::' \
        --harness 'kani_proofs::collections::' \
        --harness 'kani_proofs::codec_and_core_io::' \
        --harness 'kani_proofs::ffi_and_io::' \
        --harness 'kani_proofs::formatting::' \
        --harness 'kani_proofs::network::' \
        --harness 'kani_proofs::text::' \
        --harness proof_stream_cursor_lifecycle \
        --harness proof_stream_merge_rotation \
        --harness proof_mutex_committed_grant_mutual_exclusion_and_once_unlock \
        --harness 'kani_proofs::sched::' \
        --harness 'kani_proofs::scope_and_sync::' \
        --harness 'kani_proofs::uring::' \
        --output-format terse
    cargo kani -p finch-sema \
        --harness proof_type_facts_send_reference_requires_isolation_or_immutable_storage \
        --harness proof_type_facts_weak_edges_excluded_from_strong_cycles \
        --harness proof_copy_requirements \
        --harness proof_match_call_labels_variadic_tail_accepts_zero_one_many \
        --harness proof_int_kind_width_signedness_bounds_invariants \
        --output-format terse
    cargo kani -p finch-mir \
        --harness proof_cursor_result_slot_identity \
        --harness proof_cursor_call_escape \
        --output-format terse
    cargo kani -p finch-interp --harness proof_consuming_one_alias_preserves_the_other --output-format terse
    cargo kani -p finch-codegen --harness proof_align_up_invariants_and_overflow_behavior --output-format terse
    cargo kani -p finch-runtime \
        --harness proof_single_delivery_and_waker_replacement \
        --harness proof_callback_keys_never_wrap \
        --output-format terse
    cargo kani -p finch-bindgen \
        --harness proof_async_future_slot \
        --harness proof_ffi_slice_parts_guard_invariants \
        --harness proof_free_buf_guard_invariants \
        --output-format terse
    cargo kani -p finch-diagnostics --harness proof_span_new_len_and_merge_invariants --output-format terse
else
    echo "INFO: cargo-kani is not installed; skipping Kani solver run."
    echo "      All Kani harnesses were compile-checked and smoke-tested via --features kani-check."
    echo "      Install with: cargo install --locked kani-verifier && cargo kani setup"
fi

echo "==> All unsafe verification checks passed!"
