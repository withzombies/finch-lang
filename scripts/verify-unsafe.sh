#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

if [[ $# -gt 1 || ( $# -eq 1 && "$1" != --native-miri ) ]]; then
    echo "Usage: $0 [--native-miri]" >&2
    exit 2
fi

source scripts/runtime_traces/safety-lock.sh

if [[ "${1:-}" != --native-miri ]] && ! cargo kani --version >/dev/null 2>&1; then
    echo "ERROR: the full safety check requires Kani." >&2
    echo "Install with: cargo install --locked kani-verifier --version 0.68.0 && cargo kani setup" >&2
    echo "Use --native-miri only to run the native and Miri portion separately." >&2
    exit 1
fi

has_kani_check() {
    local crate="$1"
    [[ -f "crates/${crate}/Cargo.toml" ]] && grep -q '^kani-check[[:space:]]*=' "crates/${crate}/Cargo.toml"
}

echo "==> [1/5] Native tests, kani-check Clippy/smoke tests and production unsafe tags"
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

echo "    -> every order of memory in the models of the actor search"
cargo run --release --locked --manifest-path stress/actor_search_model/Cargo.toml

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
        "${miri[@]}" -p finch-rt --no-default-features --test memory_and_collections --test local_cycles --ignore-rust-version
        "${miri[@]}" -p finch-rt --no-default-features --test batteries_sys_test --ignore-rust-version
        # The suite uses deterministic scheduler hooks. Its real-time case
        # opts out under Miri, so run every remaining test in both models.
        "${miri[@]}" -p finch-rt --no-default-features --test sync_and_scopes --ignore-rust-version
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
        "${miri[@]}" -p finch-text --lib --ignore-rust-version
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
    exit 1
fi

if [[ "${1:-}" == --native-miri ]]; then
    echo "==> Native and Miri checks complete. Run scripts/verify-kani.sh for bounded proofs."
    exit 0
fi

echo "==> [5/5] Kani bounded model-checking proofs"
./scripts/verify-kani.sh

echo "==> All unsafe verification checks passed!"
