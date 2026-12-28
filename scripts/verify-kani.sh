#!/usr/bin/env bash
# Run the selected bounded proofs locally, or one disjoint group per CI runner.
set -euo pipefail
cd "$(dirname "$0")/.."
group=${1:-all}
case "$group" in
    runtime|scheduler|compiler|all) ;;
    *) echo "Usage: $0 [runtime|scheduler|compiler|all]" >&2; exit 2 ;;
esac

source scripts/runtime_traces/safety-lock.sh
python3 -I scripts/test-kani-results.py
python3 -I scripts/test-kani-contracts.py
python3 -I scripts/test-kani-mutations.py
python3 -I scripts/test-kani-reach.py
python3 -I scripts/test-kani-memory.py
# A shared Cargo target can reuse a different checkout's proof when an
# archive preserves older mtimes. Start empty for the inventory and solver.
# Keep intermediates on the requested volume and share only within this run.
base=${CARGO_TARGET_DIR:-"$PWD/target"}
mkdir -p "$base"
work=$(mktemp -d "$(cd "$base" && pwd)/finch-kani.XXXXXXXX")
trap 'rm -r "$work"' EXIT
export CARGO_TARGET_DIR="$work/target"
export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"

# The longest time one proof may take. Raise it for a slow machine, not for a
# slow proof: give that proof a smaller bound instead.
limit=${FINCH_KANI_HARNESS_TIMEOUT:-10m}
# kani_memory.py stops a proof above 8 GB. FINCH_KANI_MEMORY_GB sets another limit, and
# FINCH_KANI_PEAKS names a file for the largest memory of each proof.
memory=(python3 -I scripts/kani_memory.py --peaks "${FINCH_KANI_PEAKS:-$work/peaks.tsv}" --)

# Kani reports unreachable cover goals but can still return success. Preserve
# its exit status with pipefail and check every result in this invocation.
verify_batch() {
    local batch=$1 package=$1 proof
    shift
    case "$batch" in
        runtime|streams|scheduler) package=finch-rt ;;
    esac
    # Proofs live in library modules. Do not recompile their dependencies
    # for the CLI binaries in finch-pkg, finch-lsp and finchc.
    # A proof that does not end within the limit fails the run: kani_results.py
    # rejects a solver timeout. A loop that Kani cannot bound never ends, so
    # this also rejects a proof with such a loop and no kani::unwind.
    local args=(-p "$package" --lib --output-format terse
                -Z stubbing -Z function-contracts -Z mem-predicates
                -Z unstable-options --harness-timeout "$limit")
    if [[ "$package" == finch-rt ]]; then
        args+=(--no-default-features)
    fi
    if [[ $# -eq 0 ]]; then
        echo "Missing Kani harnesses for $batch" >&2
        exit 1
    fi
    # Run the full ABI crate, then compare Kani's list with the declarations.
    if [[ "$package" != finch-abi ]]; then
        args+=(--exact)
        for proof in "$@"; do args+=(--harness "$proof"); done
    fi
    "${memory[@]}" cargo kani "${args[@]}" 2>&1 | tee "$work/results"
    python3 -I scripts/kani_results.py "$work/results" "$batch" "$@"
    # Record only the exact proofs whose solver results and covers passed.
    for proof in "$@"; do printf '%s\t%s\n' "$batch" "$proof"; done >> "$work/checked.tsv"
}

verify_selected() {
    local batch proof
    local proofs=()
    while read -r batch proof; do
        if [[ "$batch" == "$1" ]]; then proofs+=("$proof"); fi
    done < "$work/selection"
    verify_batch "$1" "${proofs[@]}"
}

# Inspect the actual generated code with the same parser used for source.
# Keep the emitted test program and every solver sidecar in this run's directory.
unset FINCH_BINDGEN_AUDIT_DIR
if [[ "$group" == all || "$group" == compiler ]]; then
    export FINCH_BINDGEN_AUDIT_DIR="$work/shims"
    mkdir "$FINCH_BINDGEN_AUDIT_DIR"
    cargo test --locked -p finch-bindgen --test audit_generated -- audit_generated_shims --exact
fi
FINCH_KANI_INVENTORY="$work/selection" cargo test --locked -p finch-rt \
    --test unsafe_kani_coverage -- --nocapture

if [[ "$group" == all || "$group" == runtime ]]; then
    verify_selected runtime
fi
if [[ "$group" == all || "$group" == scheduler ]]; then
    verify_selected streams
    verify_selected scheduler
fi

if [[ "$group" == all || "$group" == compiler ]]; then
    # Every harness of every crate is in the selection. None is listed here,
    # so a new one cannot be left out.
    verify_selected finch-abi
    verify_selected finchc
    verify_selected finch-pkg
    verify_selected finch-lint
    verify_selected finch-lsp
    verify_selected finch-syntax
    verify_selected finch-text
    verify_selected finch-sema
    verify_selected finch-mir
    verify_selected finch-interp
    verify_selected finch-codegen
    verify_selected finch-runtime
    verify_selected finch-bindgen
    verify_selected finch-diagnostics

    # Check the emitted standalone entry points too. The Kani fixture takes
    # the normal return through catch_unwind, so always run Rust natively.
    cat "$FINCH_BINDGEN_AUDIT_DIR/standalone.rs" \
        crates/finch-bindgen/tests/fixtures/audit_target.rs \
        crates/finch-bindgen/tests/fixtures/audit_calls.rs > "$work/generated_audit.rs"
    rustc --edition=2024 -Dwarnings --test "$work/generated_audit.rs" -o "$work/generated_test"
    "$work/generated_test"
    RUSTFLAGS=--edition=2024 "${memory[@]}" kani "$work/generated_audit.rs" -Z stubbing -Z function-contracts -Z mem-predicates \
        --output-format terse 2>&1 | tee "$work/results"
    python3 -I scripts/kani_results.py "$work/results" generated-shims \
        proof_generated_handle_calls proof_generated_spans_and_outputs proof_generated_async_entry

    # A crate that has harnesses and was not run above fails here.
    while read -r batch; do
        case "$batch" in runtime|streams|scheduler) continue ;; esac
        if ! grep -q "^$batch$(printf '\t')" "$work/checked.tsv"; then
            echo "Kani gate failed: the harnesses of $batch were not run" >&2
            exit 1
        fi
    done < <(cut -f1 "$work/selection" | sort -u)
fi

# Runtime contracts are proved in the runtime batch. The scheduler job
# exercises their preconditions but does not own any direct proofs.
if [[ "$group" != scheduler ]]; then
    python3 -I scripts/kani_contracts.py "$work" "$group"
fi
