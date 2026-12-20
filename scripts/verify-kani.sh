#!/usr/bin/env bash
# Run all the bounded proofs locally, or one disjoint group per CI runner.
set -euo pipefail
cd "$(dirname "$0")/.."
group=${1:-all}
case "$group" in
    runtime|scheduler|compiler|all) ;;
    *) echo "Usage: $0 [runtime|scheduler|compiler|all]" >&2; exit 2 ;;
esac

if [[ "$group" == all || "$group" == runtime ]]; then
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
        --output-format terse
fi

if [[ "$group" == all || "$group" == scheduler ]]; then
    # Release the verifier's working set between the stream model and the
    # register proofs. Both use the same production runtime as the other group.
    cargo kani -p finch-rt --no-default-features -Z stubbing \
        --harness proof_stream_cursor_lifecycle \
        --harness proof_stream_merge_rotation \
        --output-format terse
    cargo kani -p finch-rt --no-default-features -Z stubbing \
        --harness proof_mutex_committed_grant_mutual_exclusion_and_once_unlock \
        --harness 'kani_proofs::sched::' \
        --harness 'kani_proofs::sched_x64::' \
        --harness 'kani_proofs::scope_and_sync::' \
        --harness 'kani_proofs::uring::' \
        --output-format terse
fi

if [[ "$group" == all || "$group" == compiler ]]; then
    cargo kani -p finch-abi --output-format terse
    cargo kani -p finch-sema \
        --harness proof_type_facts_send_reference_requires_isolation_or_immutable_storage \
        --harness proof_type_facts_weak_edges_excluded_from_strong_cycles \
        --harness proof_copy_requirements \
        --harness proof_match_call_labels_variadic_tail_accepts_zero_one_many \
        --harness proof_int_kind_width_signedness_bounds_invariants \
        --harness proof_int_literal_magnitude_and_sign \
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
fi
