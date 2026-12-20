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

echo "==> [2/5] Native assembly, register preservation and object code"
./scripts/verify-asm.sh

# A target argument asks Miri to model that target's OS and layout. It does
# not enable inline assembly. The native tests above provide that coverage.
toolchain="${FINCH_MIRI_TOOLCHAIN:-nightly}"
if cargo "+$toolchain" miri --version >/dev/null 2>&1; then
    miri=(cargo "+$toolchain" miri test --locked)
    if [[ -n "${FINCH_MIRI_TARGET:-}" ]]; then
        miri+=(--target "$FINCH_MIRI_TARGET")
    fi
    for model in stacked tree; do
        export MIRIFLAGS="-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check -Zmiri-preemption-rate=0.05"
        if [[ "$model" == tree ]]; then
            echo "==> [4/5] Miri with Tree Borrows"
            MIRIFLAGS+=" -Zmiri-tree-borrows"
        else
            echo "==> [3/5] Miri with Stacked Borrows"
        fi
        "${miri[@]}" -p finch-abi --features kani-check --ignore-rust-version
        "${miri[@]}" -p finch-interp --lib --test checked_execution --ignore-rust-version
        "${miri[@]}" -p finch-rt --no-default-features --features kani-check --lib --ignore-rust-version -- --skip io::
        "${miri[@]}" -p finch-rt --no-default-features --test miri_and_model_check --ignore-rust-version
        "${miri[@]}" -p finch-rt --no-default-features --test memory_and_collections --ignore-rust-version
        "${miri[@]}" -p finch-rt --no-default-features --test batteries_sys_test --ignore-rust-version
        if grep -q 'cfg(miri)' crates/finch-rt/tests/sync_and_scopes.rs; then
            "${miri[@]}" -p finch-rt --no-default-features --test sync_and_scopes --ignore-rust-version
        fi
        if [[ -f "crates/finch-rt/tests/mega_kani_smoke.rs" ]]; then
            "${miri[@]}" -p finch-rt --no-default-features --test mega_kani_smoke --ignore-rust-version
        fi

        # Compiler & tooling Miri suites
        if has_kani_check "finch-diagnostics"; then
            "${miri[@]}" -p finch-diagnostics --features kani-check --ignore-rust-version
        else
            "${miri[@]}" -p finch-diagnostics --lib --ignore-rust-version
        fi
        if has_kani_check "finch-syntax"; then
            "${miri[@]}" -p finch-syntax --features kani-check --lib --ignore-rust-version
        else
            "${miri[@]}" -p finch-syntax --lib --ignore-rust-version
        fi
        if has_kani_check "finch-fmt"; then
            "${miri[@]}" -p finch-fmt --features kani-check --lib --ignore-rust-version
        else
            "${miri[@]}" -p finch-fmt --lib --ignore-rust-version
        fi
        if has_kani_check "finch-mir"; then
            "${miri[@]}" -p finch-mir --features kani-check --lib --ignore-rust-version
        fi
        if has_kani_check "finch-lsp"; then
            "${miri[@]}" -p finch-lsp --features kani-check --lib --ignore-rust-version
        else
            "${miri[@]}" -p finch-lsp --lib position --ignore-rust-version
        fi
        if [[ -f "crates/finch-bindgen/tests/miri_ffi_shims.rs" ]]; then
            "${miri[@]}" -p finch-bindgen --test miri_ffi_shims --ignore-rust-version
        fi
        "${miri[@]}" -p finch-runtime --lib --ignore-rust-version
    done
    unset MIRIFLAGS
else
    echo "ERROR: cargo +$toolchain miri is not installed." >&2
    echo "Install with: rustup toolchain install $toolchain --component miri rust-src" >&2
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
        --harness 'kani_proofs::sched_x64::' \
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
