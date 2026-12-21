"""Validate Kani 0.68 terse output, including cover goals that don't affect its exit code."""

from pathlib import Path
import re
import sys

# A misplaced cfg or deleted cover! can otherwise turn "all reached" into zero
# obligations. These are minimum counts. Every additional goal must pass too.
REQUIRED = {
    # The ABI crate runs without a filter. Include new harnesses automatically
    # and check that dropping an existing proof cannot turn the job green.
    "finch-abi": {
        "kani_proofs::proof_type_flags_bitfield_predicates": 0,
        "kani_proofs::proof_supported_target_triple_roundtrip": 0,
        "kani_proofs::proof_existential_box_inline_vs_heap_layout": 0,
        "kani_proofs::proof_outcome_header_16b_payload_alignment": 0,
        "kani_proofs::proof_call_status_discriminant_bijection": 0,
        "kani_proofs::proof_buffer_header_uniqueness_and_borrow_pinning": 0,
        "kani_proofs::proof_rc_mode_word_classification": 0,
        "kani_proofs::proof_aligned_payload_offset_bounds_and_alignment": 0,
        "kani_proofs::proof_obj_header_3bit_tag_roundtrip": 0,
    },
    "runtime": {
        "kani_proofs::arc::proof_arc_cycle_collector_transitions_and_traversability": 3,
        "kani_proofs::arc::proof_actor_graph_lifetime": 8,
        "kani_proofs::collections::proof_collection_ownership_descriptors": 4,
        "kani_proofs::mega_arc_weak::proof_arc_real_local_shared_lifecycle_zero_leak": 2,
        "kani_proofs::mega_arc_weak::proof_arc_real_alloc_shared_starts_negative_one": 2,
        "kani_proofs::mega_utf8_codec::proof_utf8_real_rt_string_slice_utf8_soundness": 2,
        "kani_proofs::mega_utf8_codec::proof_utf8_exact_byte_equality_non_normalizing": 2,
        "kani_proofs::mega_utf8_codec::proof_utf8_real_string_from_utf8_roundtrip_zero_leak": 2,
        "kani_proofs::codec_and_core_io::proof_core_io_print_c_abi_null_and_primitives": 4,
    },
    "scheduler": {
        "kani_proofs::sched::proof_guarded_segment_handoff": 6,
        "kani_proofs::sched::proof_guarded_segment_pool_lifetime": 2,
        "kani_proofs::sched::proof_native_stack_borrowed_call": 3,
        "kani_proofs::uring::proof_uring_inflight_buffer_ownership_lifecycle": 6,
        "kani_proofs::scope_and_sync::proof_par_result_ownership": 10,
        "kani_proofs::mega_sync_protocols::proof_real_semaphore_try_acquire_release_conservation": 2,
        "kani_proofs::sched::proof_worker_local_dispatch_and_stealing": 3,
        "kani_proofs::mega_sched_arm64::proof_scope_cancel_mask_depth_nesting": 2,
        "kani_proofs::sched::proof_guarded_stack_layout_and_alignment": 2,
        "kani_proofs::sched::proof_poller_kqueue_timer_and_slot_recycling": 4,
        "kani_proofs::scope_and_sync::proof_timeout_three_exit_env_cleanup_and_trampoline": 7,
        "kani_proofs::scope_and_sync::proof_scope_child_entry_and_publication": 5,
        "kani_proofs::sched::proof_task_exclusive_ownership_and_send_sync": 2,
        "kani_proofs::sched::proof_worker_tls_null_and_field_access_safety": 2,
        "kani_proofs::sched::proof_sleep_millis_conversion": 2,
    },
    "finch-codegen": {
        "kani_proofs::proof_align_up_invariants_and_overflow_behavior": 3,
        "kani_proofs::proof_struct_packing_two_and_three_fields": 3,
        "kani_proofs::proof_tagged_enum_layout_invariants": 4,
        "kani_proofs::proof_three_exit_outcome_header_layout": 5,
    },
    "finch-runtime": {
        "kani_proofs::proof_callback_keys_never_wrap": 3,
        "kani_proofs::proof_single_delivery_and_waker_replacement": 6,
    },
    "finch-bindgen": {
        "kani_proofs::proof_ffi_slice_parts_guard_invariants": 4,
        "kani_proofs::proof_free_buf_guard_invariants": 6,
        "kani_proofs::proof_async_future_slot": 4,
    },
    "streams": {
        "kani_proofs::tbb_engine::proof_pool_slot_quota_and_sibling_decision": 5,
    },
    "finch-mir": {
        "kani_proofs::proof_cursor_call_escape": 5,
    },
    "finch-sema": {
        "kani_proofs::proof_max_invocations_seq_and_branch_algebra": 5,
        "kani_proofs::proof_int_kind_width_signedness_bounds_invariants": 3,
        "kani_proofs::proof_int_literal_magnitude_and_sign": 5,
        "kani_proofs::proof_type_facts_weak_edges_excluded_from_strong_cycles": 4,
        "kani_proofs::proof_type_facts_send_reference_requires_isolation_or_immutable_storage": 5,
        "kani_proofs::proof_copy_requirements": 3,
        "kani_proofs::proof_uniform_offset": 2,
        "kani_proofs::proof_random_signed_bounds": 2,
        "kani_proofs::proof_endian_offset_and_bytes": 2,
    },
}

HARNESS = re.compile(r"^Checking harness ([\w:]+)\.\.\.\s*$", re.MULTILINE)
CHECKS = re.compile(r"^ \*\* (\d+) of (\d+) failed(?: \((\d+) unreachable\))?$")
COVERS = re.compile(r"^ \*\* (\d+) of (\d+) cover properties satisfied$")


def check_harness(name, output, minimum=0):
    """Require a complete result, reachable checks and every reported cover."""
    lines = output.splitlines()
    if [s for s in lines if s.startswith("VERIFICATION:-")] != ["VERIFICATION:- SUCCESSFUL"]:
        raise ValueError(f"{name} has no unique successful result")
    properties = [line for line in lines if line.lstrip().startswith("**")]
    checks = CHECKS.fullmatch(properties[0]) if properties else None
    if not checks or len(properties) > 2:
        raise ValueError(f"{name} has an unexpected result format")
    failures, total, unreachable = [int(n or 0) for n in checks.groups()]
    if failures or total <= unreachable:
        raise ValueError(f"{name} has failures or no reachable checks")
    goals = 0
    if len(properties) == 2:
        covers = COVERS.fullmatch(properties[1])
        if not covers:
            raise ValueError(f"{name} has an unexpected coverage report")
        reached, goals = map(int, covers.groups())
        if reached != goals or goals == 0:
            raise ValueError(f"{name} reached {reached} of {goals} cover goals")
    if goals < minimum:
        raise ValueError(f"{name} reported {goals} cover goals, expected at least {minimum}")
    return goals


def validate(output, batch, expected):
    parts = HARNESS.split(output)
    runs = list(zip(parts[1::2], parts[2::2]))
    seen = {name for name, _ in runs}
    if not runs or len(runs) != len(seen):
        raise ValueError("no harnesses or duplicate harness results")
    if expected and (seen != set(expected) or len(runs) != len(expected)):
        raise ValueError(f"harness selection differs from results {sorted(seen ^ set(expected))}")
    required = REQUIRED.get(batch, {})
    missing = required.keys() - seen
    if missing:
        raise ValueError(f"missing required harnesses {sorted(missing)}")
    goals = sum(check_harness(name, text, required.get(name, 0)) for name, text in runs)
    last = f"Complete - {len(runs)} successfully verified harnesses, 0 failures, {len(runs)} total."
    summaries = re.findall(r"^Complete - .+$", output, re.MULTILINE)
    if summaries != [last] or last not in runs[-1][1]:
        raise ValueError(f"missing or inconsistent final summary, expected {last!r}")
    return len(runs), goals


if __name__ == "__main__":
    log, batch, *expected = sys.argv[1:]
    try:
        count, covers = validate(Path(log).read_text(), batch, expected)
    except ValueError as error:
        sys.exit(f"Kani gate failed for {batch} — {error}")
    print(f"Verified {batch} — harnesses {count}, cover goals reached {covers}")
