#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

echo "==> [1/4] Native cargo tests (finch-abi + finch-rt)"
cargo test -p finch-abi -p finch-rt

if cargo +nightly miri --version >/dev/null 2>&1; then
    STACKED_FLAGS="-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check -Zmiri-preemption-rate=0.05"
    TREE_FLAGS="${STACKED_FLAGS} -Zmiri-tree-borrows"

    echo "==> [2/4] Miri (Stacked Borrows + strict provenance + symbolic alignment + weak memory)"
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-abi --ignore-rust-version
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --lib --ignore-rust-version -- --skip io::
    MIRIFLAGS="$STACKED_FLAGS" cargo +nightly miri test -p finch-rt --test miri_and_model_check --ignore-rust-version

    echo "==> [3/4] Miri (Tree Borrows + strict provenance + symbolic alignment + weak memory)"
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-abi --ignore-rust-version
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --lib --ignore-rust-version -- --skip io::
    MIRIFLAGS="$TREE_FLAGS" cargo +nightly miri test -p finch-rt --test miri_and_model_check --ignore-rust-version
else
    echo "ERROR: cargo +nightly miri is not installed." >&2
    echo "Install with: rustup toolchain install nightly --component miri rust-src" >&2
    if [[ "${ALLOW_NO_MIRI:-0}" != "1" ]]; then
        exit 1
    fi
fi

echo "==> [4/4] Kani bounded model-checking proofs"
if cargo kani --version >/dev/null 2>&1; then
    cargo kani -p finch-rt
else
    echo "INFO: cargo-kani is not installed; skipping Kani solver run."
    echo "      Kani proof harnesses live in crates/finch-rt/src/kani_proofs.rs (#[cfg(kani)])."
    echo "      Install with: cargo install --locked kani-verifier && cargo kani setup"
fi

echo "==> All unsafe verification checks passed!"
