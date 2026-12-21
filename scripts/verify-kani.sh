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
python3 -I scripts/test-kani-mutations.py
# A shared Cargo target can reuse a different checkout's proof when an
# archive preserves older mtimes. Start empty for the inventory and solver.
# Keep intermediates on the requested volume and share only within this run.
base=${CARGO_TARGET_DIR:-"$PWD/target"}
mkdir -p "$base"
work=$(mktemp -d "$(cd "$base" && pwd)/finch-kani.XXXXXXXX")
trap 'rm -r "$work"' EXIT
export CARGO_TARGET_DIR="$work/target"
export CARGO_BUILD_BUILD_DIR="$CARGO_TARGET_DIR"

# Kani reports unreachable cover goals but can still return success. Preserve
# its exit status with pipefail and check every result in this invocation.
verify_batch() {
    local batch=$1 package=$1 proof
    shift
    case "$batch" in
        runtime|streams|scheduler) package=finch-rt ;;
    esac
    local args=(-p "$package" --output-format terse)
    if [[ "$package" == finch-rt ]]; then
        args+=(--no-default-features)
    fi
    # Replace external host calls and trap unexpected allocator calls.
    if [[ "$package" == finch-rt || "$package" == finch-runtime ]]; then
        args+=(-Z stubbing)
    fi
    if [[ $# -gt 0 ]]; then
        args+=(--exact)
        for proof in "$@"; do args+=(--harness "$proof"); done
    elif [[ "$package" != finch-abi ]]; then
        echo "Missing Kani harnesses for $batch" >&2
        exit 1
    fi
    cargo kani "${args[@]}" 2>&1 | tee "$work/results"
    python3 -I scripts/kani_results.py "$work/results" "$batch" "$@"
}

verify_runtime() {
    local batch proof
    local proofs=()
    while read -r batch proof; do
        if [[ "$batch" == "$1" ]]; then proofs+=("$proof"); fi
    done < "$work/runtime"
    verify_batch "$1" "${proofs[@]}"
}

if [[ "$group" != compiler ]]; then
    FINCH_KANI_INVENTORY="$work/runtime" cargo test --locked -p finch-rt \
        --test unsafe_kani_coverage -- --nocapture
fi
if [[ "$group" == all || "$group" == runtime ]]; then
    verify_runtime runtime
fi
if [[ "$group" == all || "$group" == scheduler ]]; then
    verify_runtime streams
    verify_runtime scheduler
fi

if [[ "$group" == all || "$group" == compiler ]]; then
    # Run all ABI proofs, and exact selections in the other crates.
    verify_batch finch-abi
    verify_batch finch-sema \
        kani_proofs::proof_type_facts_send_reference_requires_isolation_or_immutable_storage \
        kani_proofs::proof_type_facts_weak_edges_excluded_from_strong_cycles \
        kani_proofs::proof_copy_requirements \
        kani_proofs::proof_match_call_labels_variadic_tail_accepts_zero_one_many \
        kani_proofs::proof_int_kind_width_signedness_bounds_invariants \
        kani_proofs::proof_int_literal_magnitude_and_sign \
        kani_proofs::proof_uniform_offset \
        kani_proofs::proof_random_signed_bounds \
        kani_proofs::proof_endian_offset_and_bytes \
        kani_proofs::proof_max_invocations_seq_and_branch_algebra \
        kani_proofs::proof_floor_pair
    verify_batch finch-mir \
        kani_proofs::proof_cursor_result_slot_identity \
        kani_proofs::proof_cursor_call_escape \
        kani_proofs::grants::proof_grant_before_poll_or_call \
        kani_proofs::grants::proof_grant_join \
        kani_proofs::grants::proof_grant_replacement \
        kani_proofs::grants::proof_actor_grant \
        kani_proofs::handoff::proof_handoff_barrier_order \
        kani_proofs::handoff::proof_handoff_promotion_modes \
        kani_proofs::handoff::proof_handoff_sender_state \
        kani_proofs::handoff::proof_handoff_verifier_suffix
    verify_batch finch-interp frame::proof_consuming_one_alias_preserves_the_other
    verify_batch finch-codegen \
        kani_proofs::proof_align_up_invariants_and_overflow_behavior \
        kani_proofs::proof_struct_packing_two_and_three_fields \
        kani_proofs::proof_tagged_enum_layout_invariants \
        kani_proofs::proof_three_exit_outcome_header_layout
    verify_batch finch-runtime \
        kani_proofs::proof_single_delivery_and_waker_replacement \
        kani_proofs::proof_callback_keys_never_wrap \
        kani_proofs::host::proof_current_task_cancellation \
        kani_proofs::host::proof_host_registration
    verify_batch finch-bindgen \
        kani_proofs::proof_async_future_slot \
        kani_proofs::proof_ffi_slice_parts_guard_invariants \
        kani_proofs::proof_free_buf_guard_invariants \
        kani_proofs::shims::proof_shim_spans \
        kani_proofs::shims::proof_shim_owned_buffer \
        kani_proofs::shims::proof_shim_handle \
        kani_proofs::shims::proof_shim_output
    verify_batch finch-diagnostics kani_proofs::proof_span_new_len_and_merge_invariants
fi
