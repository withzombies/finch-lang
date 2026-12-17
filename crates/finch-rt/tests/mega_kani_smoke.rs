//! Smoke & Miri verification suite executing ALL 142 symbolic Kani proof
//! harnesses across the 5 `crates/finch-rt/src/kani_proofs/mega_*.rs` modules
//! without modifying `Cargo.toml` or `src/lib.rs`.
//!
//! Re-exports `finch_rt::{arc, codec, collections, sched, scope, sync}` at the
//! test-crate root so `crate::...` imports inside each `mega_*.rs` module
//! resolve identically both here and once `@unify-integrator` wires them into
//! `crates/finch-rt/src/kani_proofs/mod.rs`.

#[allow(unused_imports)]
use finch_rt::{arc, codec, collections, sched, scope, sync};

#[path = "../src/kani_proofs/mega_arc_weak.rs"]
mod mega_arc_weak;

#[path = "../src/kani_proofs/mega_collections_cow.rs"]
mod mega_collections_cow;

#[path = "../src/kani_proofs/mega_sync_protocols.rs"]
mod mega_sync_protocols;

#[path = "../src/kani_proofs/mega_sched_arm64.rs"]
mod mega_sched_arm64;

#[path = "../src/kani_proofs/mega_utf8_codec.rs"]
mod mega_utf8_codec;

/// Number of seeded iterations per proof harness under `cargo test` / Miri.
/// Kept compact under Miri so the entire 142-harness suite executes rapidly.
const SMOKE_SEEDS: &[u64] = if cfg!(miri) {
    &[0, 1, 42, 0xDEAD_BEEF]
} else {
    &[0, 1, 2, 7, 42, 1337, 0xDEAD_BEEF, 0xCAFE_BABE_1234_5678]
};

#[test]
fn mega_arc_weak_all_30_harnesses() {
    let harnesses: [(&str, fn()); 30] = [
        (
            "proof_arc_tagged_desc_bijection",
            mega_arc_weak::proof_arc_tagged_desc_bijection,
        ),
        (
            "proof_arc_color_mutation_orthogonal_to_buffered_and_desc",
            mega_arc_weak::proof_arc_color_mutation_orthogonal_to_buffered_and_desc,
        ),
        (
            "proof_arc_buffered_mutation_orthogonal_to_color_and_desc",
            mega_arc_weak::proof_arc_buffered_mutation_orthogonal_to_color_and_desc,
        ),
        (
            "proof_arc_tag_bit_constants_partition",
            mega_arc_weak::proof_arc_tag_bit_constants_partition,
        ),
        (
            "proof_arc_is_unique_iff_strong_one",
            mega_arc_weak::proof_arc_is_unique_iff_strong_one,
        ),
        (
            "proof_arc_local_inc_dec_inverse",
            mega_arc_weak::proof_arc_local_inc_dec_inverse,
        ),
        (
            "proof_arc_shared_inc_dec_inverse",
            mega_arc_weak::proof_arc_shared_inc_dec_inverse,
        ),
        (
            "proof_arc_overflow_guard_at_max_strong_count",
            mega_arc_weak::proof_arc_overflow_guard_at_max_strong_count,
        ),
        (
            "proof_arc_dec_hits_zero_iff_unique",
            mega_arc_weak::proof_arc_dec_hits_zero_iff_unique,
        ),
        (
            "proof_arc_promotion_preserves_magnitude_and_idempotent",
            mega_arc_weak::proof_arc_promotion_preserves_magnitude_and_idempotent,
        ),
        (
            "proof_arc_demotion_precondition_exact",
            mega_arc_weak::proof_arc_demotion_precondition_exact,
        ),
        (
            "proof_arc_real_buffer_header_demotion",
            mega_arc_weak::proof_arc_real_buffer_header_demotion,
        ),
        (
            "proof_arc_demotion_leaves_descendants_independent",
            mega_arc_weak::proof_arc_demotion_leaves_descendants_independent,
        ),
        (
            "proof_arc_demote_then_repromote_before_share",
            mega_arc_weak::proof_arc_demote_then_repromote_before_share,
        ),
        (
            "proof_arc_rc_mode_classification_exhaustive",
            mega_arc_weak::proof_arc_rc_mode_classification_exhaustive,
        ),
        (
            "proof_arc_real_local_shared_lifecycle_zero_leak",
            mega_arc_weak::proof_arc_real_local_shared_lifecycle_zero_leak,
        ),
        (
            "proof_arc_real_alloc_shared_starts_negative_one",
            mega_arc_weak::proof_arc_real_alloc_shared_starts_negative_one,
        ),
        (
            "proof_weak_upgrade_iff_strong_nonzero",
            mega_arc_weak::proof_weak_upgrade_iff_strong_nonzero,
        ),
        (
            "proof_weak_death_is_irreversible",
            mega_arc_weak::proof_weak_death_is_irreversible,
        ),
        (
            "proof_weak_control_block_dealloc_iff_strong_and_weak_zero",
            mega_arc_weak::proof_weak_control_block_dealloc_iff_strong_and_weak_zero,
        ),
        (
            "proof_weak_table_shard_index_in_bounds",
            mega_arc_weak::proof_weak_table_shard_index_in_bounds,
        ),
        (
            "proof_worklist_iterative_chain_drain_bounded",
            mega_arc_weak::proof_worklist_iterative_chain_drain_bounded,
        ),
        (
            "proof_worklist_iterative_binary_tree_drain",
            mega_arc_weak::proof_worklist_iterative_binary_tree_drain,
        ),
        (
            "proof_worklist_teardown_order_strictly_monotonic",
            mega_arc_weak::proof_worklist_teardown_order_strictly_monotonic,
        ),
        (
            "proof_cycle_type_flags_orthogonality",
            mega_arc_weak::proof_cycle_type_flags_orthogonality,
        ),
        (
            "proof_cycle_traversability_excludes_shared_and_acyclic_drop",
            mega_arc_weak::proof_cycle_traversability_excludes_shared_and_acyclic_drop,
        ),
        (
            "proof_cycle_two_node_trial_deletion_exact",
            mega_arc_weak::proof_cycle_two_node_trial_deletion_exact,
        ),
        (
            "proof_cycle_three_node_trial_deletion_exact",
            mega_arc_weak::proof_cycle_three_node_trial_deletion_exact,
        ),
        (
            "proof_cycle_color_lattice_no_white_resurrection",
            mega_arc_weak::proof_cycle_color_lattice_no_white_resurrection,
        ),
        (
            "proof_cycle_real_suspect_list_swap_remove_bijection",
            mega_arc_weak::proof_cycle_real_suspect_list_swap_remove_bijection,
        ),
    ];

    let _ = mega_arc_weak::take_failures();
    for &seed in SMOKE_SEEDS {
        mega_arc_weak::set_smoke_seed(seed);
        for &(name, f) in &harnesses {
            f();
            let failed = mega_arc_weak::take_failures();
            assert_eq!(failed, 0, "mega_arc_weak::{name} failed on seed {seed:#x}");
        }
    }
}

#[test]
fn mega_collections_cow_all_32_harnesses() {
    let harnesses: [(&str, fn()); 32] = [
        (
            "proof_array_growth_cap_overflow_and_bounds",
            mega_collections_cow::proof_array_growth_cap_overflow_and_bounds,
        ),
        (
            "proof_array_next_power_of_two_overflow_guard",
            mega_collections_cow::proof_array_next_power_of_two_overflow_guard,
        ),
        (
            "proof_array_cow_shared_spare_capacity_no_2x_explosion",
            mega_collections_cow::proof_array_cow_shared_spare_capacity_no_2x_explosion,
        ),
        (
            "proof_array_cow_unique_spare_capacity_mutates_in_place",
            mega_collections_cow::proof_array_cow_unique_spare_capacity_mutates_in_place,
        ),
        (
            "proof_array_cow_foreign_borrow_forbids_in_place",
            mega_collections_cow::proof_array_cow_foreign_borrow_forbids_in_place,
        ),
        (
            "proof_array_cow_full_buffer_grows_cleanly",
            mega_collections_cow::proof_array_cow_full_buffer_grows_cleanly,
        ),
        (
            "proof_array_empty_buffer_handle_invariants",
            mega_collections_cow::proof_array_empty_buffer_handle_invariants,
        ),
        (
            "proof_array_push_pop_lifo_roundtrip",
            mega_collections_cow::proof_array_push_pop_lifo_roundtrip,
        ),
        (
            "proof_array_real_cow_set_preserves_shared_snapshot",
            mega_collections_cow::proof_array_real_cow_set_preserves_shared_snapshot,
        ),
        (
            "proof_array_real_slice_bounds_and_values",
            mega_collections_cow::proof_array_real_slice_bounds_and_values,
        ),
        (
            "proof_array_insert_remove_exact_inverse",
            mega_collections_cow::proof_array_insert_remove_exact_inverse,
        ),
        (
            "proof_array_reverse_involution",
            mega_collections_cow::proof_array_reverse_involution,
        ),
        (
            "proof_array_concat_associative_and_length_additive",
            mega_collections_cow::proof_array_concat_associative_and_length_additive,
        ),
        (
            "proof_map_load_factor_75_overflow_safe_equivalence",
            mega_collections_cow::proof_map_load_factor_75_overflow_safe_equivalence,
        ),
        (
            "proof_map_checked_capacity_power_of_two_and_load_bound",
            mega_collections_cow::proof_map_checked_capacity_power_of_two_and_load_bound,
        ),
        (
            "proof_map_linear_probe_full_cycle_coverage",
            mega_collections_cow::proof_map_linear_probe_full_cycle_coverage,
        ),
        (
            "proof_map_triangular_probe_full_cycle_coverage",
            mega_collections_cow::proof_map_triangular_probe_full_cycle_coverage,
        ),
        (
            "proof_map_backward_shift_preserves_probe_chains",
            mega_collections_cow::proof_map_backward_shift_preserves_probe_chains,
        ),
        (
            "proof_map_tombstone_recycling_preserves_probe_chains",
            mega_collections_cow::proof_map_tombstone_recycling_preserves_probe_chains,
        ),
        (
            "proof_map_insert_idempotence_on_existing_key",
            mega_collections_cow::proof_map_insert_idempotence_on_existing_key,
        ),
        (
            "proof_map_remove_reinsert_size_conservation",
            mega_collections_cow::proof_map_remove_reinsert_size_conservation,
        ),
        (
            "proof_layout_aligned_payload_offset_invariants",
            mega_collections_cow::proof_layout_aligned_payload_offset_invariants,
        ),
        (
            "proof_dict_single_alloc_layout_disjoint_and_aligned",
            mega_collections_cow::proof_dict_single_alloc_layout_disjoint_and_aligned,
        ),
        (
            "proof_buffer_header_data_offset_aligned",
            mega_collections_cow::proof_buffer_header_data_offset_aligned,
        ),
        (
            "proof_set_union_algebraic_laws",
            mega_collections_cow::proof_set_union_algebraic_laws,
        ),
        (
            "proof_set_intersection_algebraic_laws",
            mega_collections_cow::proof_set_intersection_algebraic_laws,
        ),
        (
            "proof_set_distributive_and_absorption_laws",
            mega_collections_cow::proof_set_distributive_and_absorption_laws,
        ),
        (
            "proof_set_de_morgan_laws",
            mega_collections_cow::proof_set_de_morgan_laws,
        ),
        (
            "proof_set_difference_and_symmetric_difference_laws",
            mega_collections_cow::proof_set_difference_and_symmetric_difference_laws,
        ),
        (
            "proof_set_subset_partial_order",
            mega_collections_cow::proof_set_subset_partial_order,
        ),
        (
            "proof_set_disjointness_and_inclusion_exclusion",
            mega_collections_cow::proof_set_disjointness_and_inclusion_exclusion,
        ),
        (
            "proof_set_tombstone_table_matches_bitset_oracle",
            mega_collections_cow::proof_set_tombstone_table_matches_bitset_oracle,
        ),
    ];

    let _ = mega_collections_cow::take_failures();
    for &seed in SMOKE_SEEDS {
        mega_collections_cow::set_smoke_seed(seed);
        for &(name, f) in &harnesses {
            f();
            let failed = mega_collections_cow::take_failures();
            assert_eq!(
                failed, 0,
                "mega_collections_cow::{name} failed on seed {seed:#x}"
            );
        }
    }
}

#[test]
fn mega_sync_protocols_all_28_harnesses() {
    let harnesses: [(&str, fn()); 28] = [
        (
            "proof_parking_four_state_zero_lost_wakeups",
            mega_sync_protocols::proof_parking_four_state_zero_lost_wakeups,
        ),
        (
            "proof_parking_four_state_duplicate_unpark_no_double_enqueue",
            mega_sync_protocols::proof_parking_four_state_duplicate_unpark_no_double_enqueue,
        ),
        (
            "proof_real_park_state_machine_all_interleavings",
            mega_sync_protocols::proof_real_park_state_machine_all_interleavings,
        ),
        (
            "proof_real_park_state_machine_grant_survives_concurrent_cancel",
            mega_sync_protocols::proof_real_park_state_machine_grant_survives_concurrent_cancel,
        ),
        (
            "proof_real_park_state_machine_stale_generation_rejected",
            mega_sync_protocols::proof_real_park_state_machine_stale_generation_rejected,
        ),
        (
            "proof_real_park_state_machine_cancel_mask_defers_interruption",
            mega_sync_protocols::proof_real_park_state_machine_cancel_mask_defers_interruption,
        ),
        (
            "proof_wake_reasons_bitmask_orthogonality",
            mega_sync_protocols::proof_wake_reasons_bitmask_orthogonality,
        ),
        (
            "proof_semaphore_committed_grant_conservation_under_cancel",
            mega_sync_protocols::proof_semaphore_committed_grant_conservation_under_cancel,
        ),
        (
            "proof_mutex_committed_grant_mutual_exclusion_and_once_unlock",
            mega_sync_protocols::proof_mutex_committed_grant_mutual_exclusion_and_once_unlock,
        ),
        (
            "proof_real_semaphore_try_acquire_release_conservation",
            mega_sync_protocols::proof_real_semaphore_try_acquire_release_conservation,
        ),
        (
            "proof_semaphore_arbitrary_trace_conservation",
            mega_sync_protocols::proof_semaphore_arbitrary_trace_conservation,
        ),
        (
            "proof_mutex_recursive_acquisition_detected",
            mega_sync_protocols::proof_mutex_recursive_acquisition_detected,
        ),
        (
            "proof_with_locks_rejects_out_of_range_arities",
            mega_sync_protocols::proof_with_locks_rejects_out_of_range_arities,
        ),
        (
            "proof_with_locks_2_deadlock_freedom_symmetric",
            mega_sync_protocols::proof_with_locks_2_deadlock_freedom_symmetric,
        ),
        (
            "proof_with_locks_3_eliminates_cyclic_wait",
            mega_sync_protocols::proof_with_locks_3_eliminates_cyclic_wait,
        ),
        (
            "proof_with_locks_permutation_bijection_2_to_10",
            mega_sync_protocols::proof_with_locks_permutation_bijection_2_to_10,
        ),
        (
            "proof_with_locks_preserves_caller_arg_order_snapshots_and_replacements",
            mega_sync_protocols::proof_with_locks_preserves_caller_arg_order_snapshots_and_replacements,
        ),
        (
            "proof_with_locks_partial_acquire_rollback_releases_all_held",
            mega_sync_protocols::proof_with_locks_partial_acquire_rollback_releases_all_held,
        ),
        (
            "proof_atomic_int_try_add_returns_new_value",
            mega_sync_protocols::proof_atomic_int_try_add_returns_new_value,
        ),
        (
            "proof_atomic_int_try_fetch_add_returns_old_value",
            mega_sync_protocols::proof_atomic_int_try_fetch_add_returns_old_value,
        ),
        (
            "proof_atomic_int_positive_overflow_leaves_value_unchanged",
            mega_sync_protocols::proof_atomic_int_positive_overflow_leaves_value_unchanged,
        ),
        (
            "proof_atomic_int_negative_overflow_leaves_value_unchanged",
            mega_sync_protocols::proof_atomic_int_negative_overflow_leaves_value_unchanged,
        ),
        (
            "proof_atomic_int_exact_checked_add_equivalence",
            mega_sync_protocols::proof_atomic_int_exact_checked_add_equivalence,
        ),
        (
            "proof_atomic_compare_exchange_linearizability",
            mega_sync_protocols::proof_atomic_compare_exchange_linearizability,
        ),
        (
            "proof_service_startup_failure_rejects_all_calls",
            mega_sync_protocols::proof_service_startup_failure_rejects_all_calls,
        ),
        (
            "proof_service_bounded_mailbox_backpressure_conservation",
            mega_sync_protocols::proof_service_bounded_mailbox_backpressure_conservation,
        ),
        (
            "proof_service_drain_completes_in_flight_and_rejects_new",
            mega_sync_protocols::proof_service_drain_completes_in_flight_and_rejects_new,
        ),
        (
            "proof_service_phase_monotonicity",
            mega_sync_protocols::proof_service_phase_monotonicity,
        ),
    ];

    let _ = mega_sync_protocols::take_failures();
    for &seed in SMOKE_SEEDS {
        mega_sync_protocols::set_smoke_seed(seed);
        for &(name, f) in &harnesses {
            f();
            let failed = mega_sync_protocols::take_failures();
            assert_eq!(
                failed, 0,
                "mega_sync_protocols::{name} failed on seed {seed:#x}"
            );
        }
    }
}

#[test]
fn mega_sched_arm64_all_26_harnesses() {
    let harnesses: [(&str, fn()); 26] = [
        (
            "proof_chase_lev_owner_lifo_order",
            mega_sched_arm64::proof_chase_lev_owner_lifo_order,
        ),
        (
            "proof_chase_lev_thief_fifo_order",
            mega_sched_arm64::proof_chase_lev_thief_fifo_order,
        ),
        (
            "proof_chase_lev_last_element_cas_single_winner",
            mega_sched_arm64::proof_chase_lev_last_element_cas_single_winner,
        ),
        (
            "proof_chase_lev_wraparound_near_usize_max",
            mega_sched_arm64::proof_chase_lev_wraparound_near_usize_max,
        ),
        (
            "proof_chase_lev_task_conservation_mixed_trace",
            mega_sched_arm64::proof_chase_lev_task_conservation_mixed_trace,
        ),
        (
            "proof_chase_lev_ring_mask_in_bounds",
            mega_sched_arm64::proof_chase_lev_ring_mask_in_bounds,
        ),
        (
            "proof_scope_active_children_conservation",
            mega_sched_arm64::proof_scope_active_children_conservation,
        ),
        (
            "proof_scope_cancelled_flag_sticky_monotonic",
            mega_sched_arm64::proof_scope_cancelled_flag_sticky_monotonic,
        ),
        (
            "proof_scope_par_let_first_error_arbitration",
            mega_sched_arm64::proof_scope_par_let_first_error_arbitration,
        ),
        (
            "proof_scope_drain_regression_f234523_unstarted_tasks",
            mega_sched_arm64::proof_scope_drain_regression_f234523_unstarted_tasks,
        ),
        (
            "proof_scope_nested_cancellation_downward_only",
            mega_sched_arm64::proof_scope_nested_cancellation_downward_only,
        ),
        (
            "proof_scope_cancel_mask_depth_nesting",
            mega_sched_arm64::proof_scope_cancel_mask_depth_nesting,
        ),
        (
            "proof_arm64_sp_16_byte_alignment",
            mega_sched_arm64::proof_arm64_sp_16_byte_alignment,
        ),
        (
            "proof_arm64_native_stack_mask_neg_16_equivalence",
            mega_sched_arm64::proof_arm64_native_stack_mask_neg_16_equivalence,
        ),
        (
            "proof_arm64_apple_silicon_16k_page_rounding",
            mega_sched_arm64::proof_arm64_apple_silicon_16k_page_rounding,
        ),
        (
            "proof_arm64_linux_4k_page_and_default_stack_multiples",
            mega_sched_arm64::proof_arm64_linux_4k_page_and_default_stack_multiples,
        ),
        (
            "proof_arm64_guarded_stack_region_disjointness",
            mega_sched_arm64::proof_arm64_guarded_stack_region_disjointness,
        ),
        (
            "proof_arm64_stp_ldp_imm7_encoding_bijection",
            mega_sched_arm64::proof_arm64_stp_ldp_imm7_encoding_bijection,
        ),
        (
            "proof_arm64_stp_ldp_rejects_unaligned_and_out_of_range",
            mega_sched_arm64::proof_arm64_stp_ldp_rejects_unaligned_and_out_of_range,
        ),
        (
            "proof_arm64_context_switch_all_stp_ldp_offsets_valid",
            mega_sched_arm64::proof_arm64_context_switch_all_stp_ldp_offsets_valid,
        ),
        (
            "proof_arm64_cpu_context_size_and_alignment",
            mega_sched_arm64::proof_arm64_cpu_context_size_and_alignment,
        ),
        (
            "proof_arm64_cpu_context_20_callee_saved_and_sp_pairwise_disjoint",
            mega_sched_arm64::proof_arm64_cpu_context_20_callee_saved_and_sp_pairwise_disjoint,
        ),
        (
            "proof_arm64_cpu_context_stp_pairs_contiguous",
            mega_sched_arm64::proof_arm64_cpu_context_stp_pairs_contiguous,
        ),
        (
            "proof_arm64_context_switch_save_restore_preserves_state",
            mega_sched_arm64::proof_arm64_context_switch_save_restore_preserves_state,
        ),
        (
            "proof_arm64_outcome_header_abi_layout_exact",
            mega_sched_arm64::proof_arm64_outcome_header_abi_layout_exact,
        ),
        (
            "proof_arm64_call_on_stack_frame_balance_and_alignment",
            mega_sched_arm64::proof_arm64_call_on_stack_frame_balance_and_alignment,
        ),
    ];

    let _ = mega_sched_arm64::take_failures();
    for &seed in SMOKE_SEEDS {
        mega_sched_arm64::set_smoke_seed(seed);
        for &(name, f) in &harnesses {
            f();
            let failed = mega_sched_arm64::take_failures();
            assert_eq!(
                failed, 0,
                "mega_sched_arm64::{name} failed on seed {seed:#x}"
            );
        }
    }
}

#[test]
fn mega_utf8_codec_all_26_harnesses() {
    let harnesses: [(&str, fn()); 27] = [
        (
            "proof_utf8_byte_classification_exhaustive_partition",
            mega_utf8_codec::proof_utf8_byte_classification_exhaustive_partition,
        ),
        (
            "proof_utf8_continuation_and_char_boundary_soundness",
            mega_utf8_codec::proof_utf8_continuation_and_char_boundary_soundness,
        ),
        (
            "proof_utf8_two_byte_validation_matches_std",
            mega_utf8_codec::proof_utf8_two_byte_validation_matches_std,
        ),
        (
            "proof_utf8_three_byte_rejects_overlong_and_surrogates",
            mega_utf8_codec::proof_utf8_three_byte_rejects_overlong_and_surrogates,
        ),
        (
            "proof_utf8_four_byte_rejects_overlong_and_above_max_scalar",
            mega_utf8_codec::proof_utf8_four_byte_rejects_overlong_and_above_max_scalar,
        ),
        (
            "proof_utf8_checked_slice_soundness",
            mega_utf8_codec::proof_utf8_checked_slice_soundness,
        ),
        (
            "proof_utf8_real_rt_string_slice_utf8_soundness",
            mega_utf8_codec::proof_utf8_real_rt_string_slice_utf8_soundness,
        ),
        (
            "proof_utf8_real_rt_string_from_utf8_array_soundness",
            mega_utf8_codec::proof_utf8_real_rt_string_from_utf8_array_soundness,
        ),
        (
            "proof_utf8_exact_byte_equality_non_normalizing",
            mega_utf8_codec::proof_utf8_exact_byte_equality_non_normalizing,
        ),
        (
            "proof_hash_fnv1a_determinism_and_single_bit_sensitivity",
            mega_utf8_codec::proof_hash_fnv1a_determinism_and_single_bit_sensitivity,
        ),
        (
            "proof_hash_real_siphash_1_3_determinism",
            mega_utf8_codec::proof_hash_real_siphash_1_3_determinism,
        ),
        (
            "proof_utf8_normalization_form_u8_bijection",
            mega_utf8_codec::proof_utf8_normalization_form_u8_bijection,
        ),
        (
            "proof_utf8_real_string_from_utf8_roundtrip_zero_leak",
            mega_utf8_codec::proof_utf8_real_string_from_utf8_roundtrip_zero_leak,
        ),
        (
            "proof_utf8_byte_len_ge_scalar_count_eq_iff_ascii",
            mega_utf8_codec::proof_utf8_byte_len_ge_scalar_count_eq_iff_ascii,
        ),
        (
            "proof_codec_varint_u64_roundtrip_all_values",
            mega_utf8_codec::proof_codec_varint_u64_roundtrip_all_values,
        ),
        (
            "proof_codec_varint_rejects_truncation_and_overflow",
            mega_utf8_codec::proof_codec_varint_rejects_truncation_and_overflow,
        ),
        (
            "proof_codec_length_prefix_roundtrip_and_overflow_rejection",
            mega_utf8_codec::proof_codec_length_prefix_roundtrip_and_overflow_rejection,
        ),
        (
            "proof_codec_strict_record_rejects_duplicate_keys",
            mega_utf8_codec::proof_codec_strict_record_rejects_duplicate_keys,
        ),
        (
            "proof_codec_strict_record_rejects_unknown_keys",
            mega_utf8_codec::proof_codec_strict_record_rejects_unknown_keys,
        ),
        (
            "proof_codec_null_allowed_iff_optional",
            mega_utf8_codec::proof_codec_null_allowed_iff_optional,
        ),
        (
            "proof_codec_missing_key_allowed_iff_has_default",
            mega_utf8_codec::proof_codec_missing_key_allowed_iff_has_default,
        ),
        (
            "proof_codec_field_tri_state_distinction",
            mega_utf8_codec::proof_codec_field_tri_state_distinction,
        ),
        (
            "proof_codec_json_escape_no_raw_control_or_unescaped_quote",
            mega_utf8_codec::proof_codec_json_escape_no_raw_control_or_unescaped_quote,
        ),
        (
            "proof_codec_json_strict_int_syntax",
            mega_utf8_codec::proof_codec_json_strict_int_syntax,
        ),
        (
            "proof_codec_tiny_ident_grammar_exact",
            mega_utf8_codec::proof_codec_tiny_ident_grammar_exact,
        ),
        (
            "proof_codec_rfc8259_whitespace_exact",
            mega_utf8_codec::proof_codec_rfc8259_whitespace_exact,
        ),
        (
            "proof_codec_real_rt_codec_json_quote_zero_leak",
            mega_utf8_codec::proof_codec_real_rt_codec_json_quote_zero_leak,
        ),
    ];

    let _ = mega_utf8_codec::take_failures();
    for &seed in SMOKE_SEEDS {
        mega_utf8_codec::set_smoke_seed(seed);
        for &(name, f) in &harnesses {
            f();
            let failed = mega_utf8_codec::take_failures();
            assert_eq!(
                failed, 0,
                "mega_utf8_codec::{name} failed on seed {seed:#x}"
            );
        }
    }
}
