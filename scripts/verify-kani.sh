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
    # Proofs live in library modules. Do not recompile their dependencies
    # for the CLI binaries in finch-pkg, finch-lsp and finchc.
    local args=(-p "$package" --lib --output-format terse
                -Z stubbing -Z function-contracts -Z mem-predicates)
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
    cargo kani "${args[@]}" 2>&1 | tee "$work/results"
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
    verify_selected finch-abi
    verify_batch finchc \
        doctest::fence::proof_fence_end \
        doctest::fence::proof_fence_pair
    verify_batch finch-pkg \
        workspace::contracts::proof_directory_scope_contract \
        workspace::contracts::proof_library_scope_difference
    verify_batch finch-lint \
        fixes::contracts::proof_edit_span_contract \
        fixes::contracts::proof_following_edit_preserves_unicode
    verify_batch finch-lsp \
        contracts::proof_line_column_contract \
        contracts::proof_incremental_edit_coordinates
    verify_batch finch-fmt \
        scanner::contracts::proof_closing_hashes \
        scanner::contracts::proof_raw_body_boundary
    verify_batch finch-syntax \
        lexer::contracts::proof_cursor_byte_offset \
        lexer::contracts::proof_raw_string_opener
    verify_batch finch-text \
        contracts::proof_grouped_len \
        contracts::proof_grouped_padding
    verify_batch finch-sema \
        ownership::forwarding::proof_forwarded_move_contract \
        ownership::forwarding::proof_forwarded_moves \
        ownership::single_use::contracts::proof_callback_invocation_limit_contract \
        ownership::single_use::contracts::proof_forwarded_callback_limit \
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
        verify::slot_contracts::proof_mir_slot_join_contract \
        verify::slot_contracts::proof_mir_predecessor_slot_update \
        kani_proofs::proof_cursor_result_slot_identity \
        kani_proofs::proof_cursor_call_escape \
        kani_proofs::proof_only_fixed_fields_can_be_borrowed \
        kani_proofs::grants::proof_grant_before_poll_or_call \
        kani_proofs::grants::proof_grant_join \
        kani_proofs::grants::proof_grant_replacement \
        kani_proofs::grants::proof_actor_grant \
        kani_proofs::handoff::proof_handoff_barrier_order \
        kani_proofs::handoff::proof_handoff_promotion_modes \
        kani_proofs::handoff::proof_handoff_sender_state \
        kani_proofs::handoff::proof_handoff_verifier_suffix
    verify_batch finch-interp \
        heap::budget::proofs::proof_interp_charge_contract \
        heap::budget::proofs::proof_interp_heap_reservation \
        frame::proof_consuming_one_alias_preserves_the_other
    verify_batch finch-codegen \
        kani_proofs::proof_native_alignment \
        kani_proofs::proof_forwarded_outcome_contract \
        kani_proofs::proof_forwarded_outcome_bytes \
        kani_proofs::proof_align_up_invariants_and_overflow_behavior \
        kani_proofs::proof_struct_packing_two_and_three_fields \
        kani_proofs::proof_tagged_enum_layout_invariants \
        kani_proofs::proof_three_exit_outcome_header_layout
    verify_selected finch-runtime
    verify_selected finch-bindgen
    verify_batch finch-diagnostics \
        kani_proofs::proof_span_construction \
        kani_proofs::proof_span_new_len_and_merge_invariants

    # Check the emitted standalone entry points too. The Kani fixture takes
    # the normal return through catch_unwind, so always run Rust natively.
    cat "$FINCH_BINDGEN_AUDIT_DIR/standalone.rs" \
        crates/finch-bindgen/tests/fixtures/audit_target.rs \
        crates/finch-bindgen/tests/fixtures/audit_calls.rs > "$work/generated_audit.rs"
    rustc --edition=2024 -Dwarnings --test "$work/generated_audit.rs" -o "$work/generated_test"
    "$work/generated_test"
    RUSTFLAGS=--edition=2024 kani "$work/generated_audit.rs" -Z stubbing -Z function-contracts -Z mem-predicates \
        --output-format terse 2>&1 | tee "$work/results"
    python3 -I scripts/kani_results.py "$work/results" generated-shims \
        proof_generated_handle_calls proof_generated_spans_and_outputs proof_generated_async_entry
fi

# Runtime contracts are proved in the runtime batch. The scheduler job
# exercises their preconditions but does not own any direct proofs.
if [[ "$group" != scheduler ]]; then
    python3 -I scripts/kani_contracts.py "$work" "$group"
fi
