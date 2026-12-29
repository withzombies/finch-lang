"""Validate Kani 0.68 terse output, including cover goals that don't affect its exit code."""

from pathlib import Path
import re
import sys

# A misplaced cfg or deleted cover! can otherwise turn "all reached" into zero
# obligations. These are minimum counts. Every additional goal must pass too.
REQUIRED = {
    "finchc": {
        "doctest::fence::proof_fence_pair": 3,
        "doctest::fence::proof_fence_end": 5,
        "kani_proofs::proof_a_signal_is_noted_once": 2,
        "kani_proofs::signals::proof_an_ignored_signal_stays_ignored": 2,
    },
    "finch-diagnostics": {
        "kani_proofs::proof_span_new_len_and_merge_invariants": 4,
        "kani_proofs::proof_span_construction": 3,
    },
    "finch-interp": {
        "heap::budget::proofs::proof_interp_heap_reservation": 5,
        "heap::budget::proofs::proof_interp_charge_contract": 5,
    },
    "finch-lint": {
        "fixes::contracts::proof_following_edit_preserves_unicode": 3,
        "fixes::contracts::proof_edit_span_contract": 5,
    },
    "finch-lsp": {
        "contracts::proof_incremental_edit_coordinates": 4,
        "contracts::proof_line_column_contract": 5,
    },
    "finch-syntax": {
        "lexer::contracts::proof_raw_string_opener": 3,
        "lexer::contracts::proof_cursor_byte_offset": 4,
        "lexer::contracts::proof_closing_hashes": 3,
        "lexer::contracts::proof_closing_hashes_of_three_quotes": 2,
    },
    "finch-text": {
        "contracts::proof_grouped_padding": 3,
        "contracts::proof_grouped_len": 4,
    },
    # The ABI crate runs without a filter. Include new harnesses automatically
    # and check that dropping an existing proof cannot turn the job green.
    "finch-abi": {
        "kani_proofs::proof_buffer_dimensions": 4,
        "kani_proofs::proof_witness_table_read_only_lookup": 10,
        "kani_proofs::proof_type_flags_bitfield_predicates": 4,
        "kani_proofs::proof_supported_target_triple_roundtrip": 3,
        "kani_proofs::proof_existential_box_inline_vs_heap_layout": 4,
        "kani_proofs::proof_outcome_header_16b_payload_alignment": 4,
        "kani_proofs::proof_call_status_discriminant_bijection": 4,
        "kani_proofs::proof_buffer_header_uniqueness_and_borrow_pinning": 13,
        "kani_proofs::proof_rc_mode_word_classification": 4,
        "kani_proofs::proof_aligned_payload_offset_bounds_and_alignment": 4,
        "kani_proofs::proof_obj_header_3bit_tag_roundtrip": 4,
    },
    "runtime": {
        "kani_proofs::mutex_abi::proof_mutex_c_abi_multi": 1,
        "kani_proofs::mutex_abi::proof_mutex_c_abi_multi_cancel": 1,
        "kani_proofs::mutex_abi::proof_mutex_c_abi_multi_refusals": 1,
        "kani_proofs::mutex_abi::proof_mutex_c_abi_single": 1,
        "kani_proofs::task_contracts::proof_first_dispatch_contract": 2,
        "kani_proofs::task_contracts::proof_child_claim_contract": 3,
        "kani_proofs::task_contracts::proof_new_task_worker_contract": 3,
        "kani_proofs::task_contracts::proof_leave_task_contract": 3,
        "kani_proofs::task_contracts::proof_held_signal_contract": 3,
        "kani_proofs::task_contracts::proof_hold_reach_contract": 2,
        "kani_proofs::task_contracts::proof_held_wait_goes_on": 3,
        "kani_proofs::task_contracts::proof_key_callbacks_restore_the_outer_mark": 3,
        "kani_proofs::task_contracts::proof_wait_cycle_verdict_contract": 5,
        "kani_proofs::task_contracts::proof_stack_extension_contract": 3,
        "kani_proofs::task_contracts::proof_segment_size_contract": 3,
        "kani_proofs::task_contracts::proof_child_admission_contract": 4,
        "kani_proofs::task_contracts::proof_task_nesting_contract": 3,
        "kani_proofs::uring::proof_file_admission": 5,
        "kani_proofs::uring::proof_descriptor_ownership": 3,
        "kani_proofs::io_calls::file::proof_io_file_leases": 4,
        "kani_proofs::codec_handles::proof_codec_document_reads": 2,
        "kani_proofs::codec_handles::outputs::proof_codec_unknown_field": 2,
        "kani_proofs::codec_handles::outputs::proof_codec_string_output": 2,
        "kani_proofs::codec_handles::outputs::proof_codec_record_output": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_non_record": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_missing_field": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_map_output": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_map_key": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_map_child": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_list_output": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_list_child": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_opened_list": 1,
        "kani_proofs::codec_handles::outputs::proof_codec_list_position": 3,
        "kani_proofs::codec_handles::outputs::proof_codec_float_output": 3,
        "kani_proofs::codec_handles::outputs::proof_codec_field_visit": 2,
        "kani_proofs::codec_handles::error_place::proof_codec_error_place": 3,
        "kani_proofs::codec_handles::outputs::proof_codec_boolean_output": 3,
        "kani_proofs::codec_handles::encoding::proof_codec_quoted_string": 2,
        "kani_proofs::codec_handles::encoding::proof_codec_json_record": 1,
        "kani_proofs::codec_handles::encoding::proof_codec_json_key": 1,
        "kani_proofs::codec_handles::encoding::proof_codec_integer_text": 2,
        "kani_proofs::codec_handles::encoding::proof_codec_encoder_finish": 1,
        "kani_proofs::codec_and_core_io::proof_codec_encoder_list_fields": 1,
        "kani_proofs::codec_and_core_io::proof_codec_encoder_float": 1,
        "kani_proofs::string::proof_string_join": 1,
        "kani_proofs::string::proof_string_split": 1,
        "kani_proofs::string::proof_string_parts": 1,
        "kani_proofs::string::proof_string_scalar_units": 1,
        "kani_proofs::string::proof_string_units": 2,
        "kani_proofs::string::proof_string_repeating": 1,
        "kani_proofs::string::proof_string_replacement": 1,
        "kani_proofs::string::proof_string_normalization": 4,
        "kani_proofs::string::proof_string_case_and_trim": 3,
        "kani_proofs::string::proof_string_search": 2,
        "kani_proofs::string::proof_string_crlf_counts": 2,
        "kani_proofs::string::proof_string_cursor_step": 3,
        "kani_proofs::string::proof_string_append_growth": 3,
        "kani_proofs::string::proof_string_append_in_place": 2,
        "kani_proofs::string::proof_string_concat_alias": 1,
        "kani_proofs::string::proof_string_concat_last_claim": 1,
        "kani_proofs::string::proof_string_concat_ownership": 5,
        "kani_proofs::string::proof_string_concat_literal": 2,
        "kani_proofs::string::proof_string_growth_contract": 3,
        "kani_proofs::string::proof_string_lossy_decoding": 1,
        "kani_proofs::string::proof_string_array_decoding": 4,
        "kani_proofs::string::proof_string_raw_input": 4,
        "kani_proofs::string::proof_string_slice_contract": 5,
        "kani_proofs::string::proof_string_layout_contract": 4,
        "kani_proofs::io_calls::file::proof_io_file_close": 2,
        "kani_proofs::io_calls::proof_io_reader_error": 2,
        "kani_proofs::io_calls::file::proof_io_file_delivery": 2,
        "kani_proofs::io_calls::file::proof_io_file_write": 2,
        "kani_proofs::io_calls::acquisition::proof_io_file_open": 2,
        "kani_proofs::io_calls::acquisition::proof_io_missing_destinations": 2,
        "kani_proofs::io_calls::acquisition::proof_io_absent_listener": 2,
        "kani_proofs::io_calls::proof_io_reader_limits": 3,
        "kani_proofs::io_calls::proof_io_absent_file": 2,
        "kani_proofs::io_calls::proof_io_absent_socket": 2,
        "kani_proofs::ffi_and_io::proof_socket_address_contract": 3,
        "kani_proofs::ffi_and_io::proof_socket_option_words": 3,
        "kani_proofs::ffi_and_io::proof_udp_buffer_sizes": 3,
        "kani_proofs::ffi_and_io::proof_udp_batch": 3,
        "kani_proofs::foreign_slots::proof_foreign_binary_view": 2,
        "kani_proofs::foreign_slots::proof_foreign_string_view": 2,
        "kani_proofs::foreign_slots::proof_foreign_buffer_delivery": 3,
        "kani_proofs::foreign_slots::proof_foreign_destination_contract": 3,
        "kani_proofs::ffi_and_io::proof_ffi_borrow_guard_pin_and_release": 3,
        "kani_proofs::collections::proof_collections_buffer_borrow_pin_conservation": 5,
        "kani_proofs::collections::proof_string_from_utf8_array_slice_kernel": 4,
        "kani_proofs::array_output::proof_array_item_storage": 2,
        "kani_proofs::array_output::proof_array_builder_publication": 4,
        "kani_proofs::array_output::proof_array_output_contract": 3,
        "kani_proofs::codec_handles::proof_codec_null_outputs": 2,
        "kani_proofs::codec_handles::proof_codec_list_bounds": 6,
        "kani_proofs::codec_handles::proof_codec_borrowed_values": 1,
        "kani_proofs::codec_handles::proof_codec_empty_input": 1,
        "kani_proofs::codec_handles::proof_codec_integer_root": 2,
        "kani_proofs::roots::proof_search_roots": 3,
        "kani_proofs::roots::proof_search_moved": 3,
        "kani_proofs::publication::proof_constant_publication": 4,
        "kani_proofs::publication::proof_publication_roots": 2,
        "kani_proofs::actor_edges::proof_actor_edges_mutex": 2,
        "kani_proofs::actor_edges::proof_actor_search_group": 2,
        "kani_proofs::actor_edges::proof_actor_search_read": 2,
        "kani_proofs::actor_edges::proof_actor_search_retain": 2,
        "kani_proofs::actor_edges::proof_actor_search_call": 2,
        "kani_proofs::actor_edges::proof_actor_search_pair": 2,
        "kani_proofs::storage::proof_buffer_storage_contract": 6,
        "kani_proofs::publication::proof_publication_shared_leaves": 1,
        "kani_proofs::publication::proof_publication_ancestors": 1,
        "kani_proofs::publication::proof_publication_transfer": 2,
        "kani_proofs::publication::proof_shared_edit_claim": 4,
        "kani_proofs::array::edit::proof_array_shared_edit": 2,
        "kani_proofs::array::edit::proof_array_shared_set": 2,
        "kani_proofs::publication::proof_shared_edit_child": 3,
        "kani_proofs::publication::proof_publication_graph": 2,
        "kani_proofs::allocation::proof_arc_variable_storage": 2,
        "kani_proofs::allocation::proof_arc_release_dispatch": 4,
        "kani_proofs::allocation::proof_arc_partial_unlink": 2,
        "kani_proofs::allocation::proof_arc_object_rollback": 2,
        "kani_proofs::arc::proof_arc_bimodal_inc_dec_and_alloc_conservation": 3,
        "kani_proofs::arc::proof_arc_uncounted_object_is_never_written": 2,
        "kani_proofs::arc::proof_arc_weak_control_block_state_machine": 1,
        "kani_proofs::array_claims::proof_array_chunk_claims": 4,
        "kani_proofs::array_claims::proof_array_chunk_contract": 4,
        "kani_proofs::array_claims::proof_array_shares_divide_exactly": 3,
        "kani_proofs::cycles::proof_cycle_purple_pass": 2,
        "kani_proofs::retire::proof_retire_variable_fields": 2,
        "kani_proofs::retire::proof_release_dead_group": 1,
        "kani_proofs::retire::proof_release_in_slices": 1,
        "kani_proofs::retire::proof_retire_in_steps": 2,
        "kani_proofs::retire::proof_retire_group_fields": 2,
        "kani_proofs::retire::proof_retire_pin_contract": 5,
        "kani_proofs::cycles::proof_cycle_trace_root": 2,
        "kani_proofs::cycles::proof_cycle_reachable_child": 2,
        "kani_proofs::cycles::proof_cycle_task_unlink": 2,
        "kani_proofs::cycles::proof_cycle_task_unlink_at_rest": 1,
        "kani_proofs::arc::proof_arc_buffer_cow_exclusivity_and_demotion": 2,
        "kani_proofs::cycles::proof_cycle_task_barriers": 2,
        "kani_proofs::cycles::proof_cycle_dispatch": 2,
        "kani_proofs::cycles::proof_cycle_last_owner": 2,
        "kani_proofs::cycles::proof_cycle_root_survives": 2,
        "kani_proofs::cycles::proof_cycle_trace": 2,
        "kani_proofs::cycles::proof_cycle_flush_survivor": 2,
        "kani_proofs::cycles::proof_cycle_suspect_swap": 2,
        "kani_proofs::cycles::proof_cycle_suspect_membership": 2,
        "kani_proofs::worklist::proof_worklist_queue_drain": 2,
        "kani_proofs::actor_edges::proof_actor_edges_report": 3,
        "kani_proofs::actor_edges::proof_actor_edges_member_list": 2,
        "kani_proofs::weak::proof_weak_declared_dead": 3,
        "kani_proofs::actor_edges::proof_actor_edges_count_contract": 3,
        "kani_proofs::actor_edges::proof_actor_edges_alias_accounting": 3,
        "kani_proofs::worklist::proof_worklist_leaf_drop": 2,
        "kani_proofs::worklist::proof_worklist_visitor_release": 2,
        "kani_proofs::weak::proof_weak_invalidation": 2,
        "kani_proofs::weak::proof_weak_slot_retarget": 2,
        "kani_proofs::weak::proof_weak_upgrade_order": 3,
        "kani_proofs::weak::proof_weak_slot_claims": 2,
        "kani_proofs::claims::proof_string_cursor_claim": 2,
        "kani_proofs::claims::proof_arc_claim_handoffs": 7,
        "kani_proofs::array::edit::proof_insertion_index_contract": 3,
        "kani_proofs::array::edit::proof_array_enlarge": 1,
        "kani_proofs::array::edit::proof_array_enlarge_large": 1,
        "kani_proofs::array::edit::proof_array_push_second": 2,
        "kani_proofs::array::edit::proof_array_push_with_room": 2,
        "kani_proofs::array::edit::proof_array_direct_read": 3,
        "kani_proofs::array::edit::proof_array_direct_edit": 2,
        "kani_proofs::array::edit::proof_array_append_all": 3,
        "kani_proofs::array::edit::proof_array_append_all_with_room": 3,
        "kani_proofs::array::edit::proof_array_spare_capacity": 2,
        "kani_proofs::array::edit::proof_array_append_alias": 2,
        "kani_proofs::array::edit::proof_array_append_shared": 2,
        "kani_proofs::array::edit::proof_array_insert_order": 5,
        "kani_proofs::array::edit::proof_array_insert_full": 1,
        "kani_proofs::array::edit::proof_array_insert_full_start": 1,
        "kani_proofs::array::edit::proof_array_insert_full_end": 1,
        "kani_proofs::array::edit::proof_array_insert_copy": 2,
        "kani_proofs::array::edit::proof_array_remove_claims": 5,
        "kani_proofs::array::proof_array_temporary_storage": 2,
        "kani_proofs::array::proof_array_release_unvisited": 1,
        "kani_proofs::array::proof_array_slice_claims": 2,
        "kani_proofs::array::proof_array_pop_transfer": 2,
        "kani_proofs::array::proof_array_set_snapshot": 2,
        "kani_proofs::array::proof_array_visit_and_destroy": 2,
        "kani_proofs::array::proof_visit_in_pieces": 3,
        "kani_proofs::array::proof_array_owned_edges": 2,
        "kani_proofs::array::proof_array_push_first": 2,
        "kani_proofs::dictionary::proof_dict_visit_children": 2,
        "kani_proofs::dictionary::proof_dict_visit_in_pieces": 2,
        "kani_proofs::dictionary::proof_dict_unique_edit": 2,
        "kani_proofs::dictionary::proof_dict_string_key_adapters": 2,
        "kani_proofs::dictionary::proof_dict_shared_singleton": 2,
        "kani_proofs::dictionary::proof_dict_shared_remove": 2,
        "kani_proofs::dictionary::proof_dict_shared_insert": 2,
        "kani_proofs::dictionary::proof_dict_scalar_key_adapters": 4,
        "kani_proofs::dictionary::proof_dict_retained_lookup": 2,
        "kani_proofs::dictionary::proof_dict_replace_children": 2,
        "kani_proofs::dictionary::proof_dict_release_children": 2,
        "kani_proofs::dictionary::proof_dict_projection_arrays": 2,
        "kani_proofs::dictionary::proof_dict_insert_in_place": 2,
        "kani_proofs::dictionary::proof_dict_merge_right_wins": 2,
        "kani_proofs::dictionary::proof_dict_lookup_wrappers": 2,
        "kani_proofs::dictionary::proof_dict_live_entries": 2,
        "kani_proofs::dictionary::proof_dict_allocation_wrappers": 2,
        "kani_proofs::set::proof_set_shared_insert": 2,
        "kani_proofs::set::proof_set_to_array": 2,
        "kani_proofs::set::proof_set_iteration": 2,
        "kani_proofs::set::proof_set_shared_remove": 2,
        "kani_proofs::set::proof_set_shared_singleton": 2,
        "kani_proofs::set::proof_set_unique_edit": 2,
        "kani_proofs::set::proof_set_reserve": 2,
        "kani_proofs::set::proof_set_key_lifetime": 2,
        "kani_proofs::set::algebra::proof_set_algebra_aliases": 3,
        "kani_proofs::set::algebra::proof_set_intersection": 2,
        "kani_proofs::set::algebra::proof_set_subtract_disjoint": 2,
        "kani_proofs::set::algebra::proof_set_subtract_larger": 4,
        "kani_proofs::set::algebra::proof_set_subtracting": 2,
        "kani_proofs::set::algebra::proof_set_subtracting_shared": 2,
        "kani_proofs::set::algebra::proof_set_subtract_last": 1,
        "kani_proofs::set::algebra::proof_set_symmetric_difference": 2,
        "kani_proofs::set::algebra::proof_set_symmetric_difference_shared": 2,
        "kani_proofs::set::algebra::proof_set_union": 2,
        "kani_proofs::set::algebra::proof_set_union_shared": 2,
        "kani_proofs::table::proof_table_capacity_and_layout": 5,
        "kani_proofs::table::proof_table_compact": 10,
        "kani_proofs::table::proof_table_copy_one_counted_column": 2,
        "kani_proofs::table::proof_table_edit_claims": 4,
        "kani_proofs::text::proof_byte_search": 3,
        "kani_proofs::text::proof_byte_search_start": 2,
        "kani_proofs::text::proof_unicode_units_adapter": 1,
        "kani_proofs::table::proof_table_equal_key": 2,
        "kani_proofs::table::proof_table_first_entry": 2,
        "kani_proofs::table::proof_table_growth": 3,
        "kani_proofs::table::proof_table_growth_shared": 3,
        "kani_proofs::table::proof_table_blocks": 2,
        "kani_proofs::collections::proof_dict_two_keys": 3,
        "kani_proofs::collections::proof_set_two_keys": 3,
        "kani_proofs::set::proof_set_relations": 3,
        "kani_proofs::set::proof_set_key_adapters": 2,
        "kani_proofs::batteries_crypto_regex::proof_batteries_mem_secret_bytes": 1,
        "kani_proofs::batteries_crypto_regex::proof_batteries_mem_secret_bytes_copy": 1,
        "kani_proofs::batteries_crypto_regex::proof_endian_word_offset": 7,
        "kani_proofs::batteries_sys::proof_batt_sys_http_header_reset": 1,
        "kani_proofs::batteries_sys::proof_batt_sys_http_socket_callback": 1,
        "kani_proofs::batteries_sys::proof_batt_sys_sqlite_tlv_and_flags": 4,
        "kani_proofs::batteries_sys::proof_packed_table_bounds": 3,
        "kani_proofs::batteries_sys::proof_sqlite_wait_budget": 2,
        "kani_proofs::open_files::proof_open_files_soft_limit": 3,
        "kani_proofs::open_files::proof_open_files_for_child": 2,
        "kani_proofs::sqlite_rows::proof_sqlite_open_statement": 2,
        "kani_proofs::sqlite_rows::proof_sqlite_kept_statement": 4,
        "kani_proofs::sqlite_rows::proof_sqlite_kept_statement_replace_first": 4,
        "kani_proofs::sqlite_rows::proof_sqlite_kept_statement_replace_second": 4,
        "kani_proofs::sqlite_rows::proof_sqlite_kept_statement_reverse": 4,
        "kani_proofs::sqlite_rows::proof_sqlite_block_copies": 2,
        "kani_proofs::arc::proof_arc_cycle_collector_transitions_and_traversability": 3,
        "kani_proofs::arc::proof_actor_graph_lifetime": 8,
        "kani_proofs::collections::proof_collection_ownership_descriptors": 4,
        "kani_proofs::mega_arc_weak::proof_arc_real_local_shared_lifecycle_zero_leak": 2,
        "kani_proofs::mega_arc_weak::proof_arc_real_alloc_shared_starts_negative_one": 2,
        "kani_proofs::mega_arc_weak::proof_cycle_real_suspect_list_swap_remove_bijection": 2,
        "kani_proofs::mega_utf8_codec::proof_utf8_real_rt_string_slice_utf8_soundness": 2,
        "kani_proofs::mega_utf8_codec::proof_utf8_exact_byte_equality_non_normalizing": 2,
        "kani_proofs::mega_utf8_codec::proof_utf8_real_string_from_utf8_roundtrip_zero_leak": 2,
        "kani_proofs::codec_and_core_io::proof_core_io_print_c_abi_null_and_primitives": 4,
    },
    "scheduler": {
        "kani_proofs::sched::proof_task_requests_are_never_lost": 3,
        "kani_proofs::scope_and_sync::proof_child_has_one_runner": 3,
        "kani_proofs::scope_and_sync::proof_claimed_call_frame": 2,
        "kani_proofs::scope_and_sync::proof_mutex_in_its_object": 1,
        "kani_proofs::scope_and_sync::proof_mutex_note": 2,
        "kani_proofs::ring_queue::proof_uring_reaped_completions": 4,
        "kani_proofs::ring_queue::proof_uring_sqe_retry": 4,
        "kani_proofs::ring_queue::proof_uring_submission_accepted": 1,
        "kani_proofs::ring_queue::proof_uring_submission_blocked": 1,
        "kani_proofs::ring_queue::proof_uring_submission_order": 1,
        "kani_proofs::uring::proof_file_worker_completion": 10,
        "kani_proofs::sched::proof_guarded_segment_handoff": 10,
        "kani_proofs::sched::proof_guarded_segment_pool_lifetime": 2,
        "kani_proofs::sched::proof_native_stack_borrowed_call": 3,
        "kani_proofs::uring::proof_uring_inflight_buffer_ownership_lifecycle": 6,
        "kani_proofs::scope_and_sync::proof_par_result_ownership": 10,
        "kani_proofs::mega_sync_protocols::proof_real_semaphore_try_acquire_release_conservation": 2,
        "kani_proofs::sched::proof_worker_local_dispatch_and_stealing": 3,
        "kani_proofs::sched::proof_refused_task_stays_queued": 2,
        "kani_proofs::mega_sched_arm64::proof_scope_cancel_mask_depth_nesting": 2,
        "kani_proofs::sched::proof_guarded_stack_layout_and_alignment": 2,
        "kani_proofs::sched::proof_poller_kqueue_timer_and_slot_recycling": 4,
        "kani_proofs::scope_and_sync::proof_timeout_three_exit_env_cleanup_and_trampoline": 7,
        "kani_proofs::scope_and_sync::proof_scope_child_entry_and_publication": 5,
        "kani_proofs::scope_and_sync::proof_semaphore_c_abi_lifecycle_and_permit_conservation": 3,
        "kani_proofs::scope_and_sync::proof_trap_site_lookup": 3,
        "kani_proofs::scope_and_sync::proof_trap_caller_outside_the_library": 3,
        "kani_proofs::scope_and_sync::proof_trap_caller_below_a_new_stack": 2,
        "kani_proofs::scope_and_sync::proof_atomic_checked_overflow": 3,
        "kani_proofs::scope_and_sync::proof_trap_addresses_of_a_start": 2,
        "kani_proofs::sched::proof_task_exclusive_ownership_and_send_sync": 2,
        "kani_proofs::sched::proof_worker_tls_null_and_field_access_safety": 4,
        "kani_proofs::sched::proof_sleep_millis_conversion": 2,
    },
    "finch-codegen": {
        "kani_proofs::proof_forwarded_outcome_bytes": 5,
        "kani_proofs::proof_forwarded_outcome_contract": 5,
        "kani_proofs::proof_native_alignment": 4,
        "kani_proofs::proof_align_up_invariants": 1,
        "kani_proofs::proof_struct_packing_two_and_three_fields": 3,
        "kani_proofs::proof_tagged_enum_layout_invariants": 4,
        "kani_proofs::proof_three_exit_outcome_header_layout": 5,
    },
    "finch-runtime": {
        "kani_proofs::proof_callback_key_transition": 3,
        "kani_proofs::host::proof_host_registration": 7,
        "kani_proofs::host::proof_current_task_cancellation": 2,
        "kani_proofs::proof_callback_keys_never_wrap": 3,
        "kani_proofs::proof_single_delivery_and_waker_replacement": 6,
    },
    "generated-shims": {
        "proof_generated_handle_calls": 4,
        "proof_generated_spans_and_outputs": 5,
        "proof_generated_async_entry": 4,
    },
    "finch-bindgen": {
        "kani_proofs::shims::proof_shim_output": 4,
        "kani_proofs::shims::proof_shim_handle": 5,
        "kani_proofs::shims::proof_shim_owned_buffer": 5,
        "kani_proofs::shims::proof_shim_spans": 6,
        "kani_proofs::proof_ffi_slice_parts_guard_invariants": 4,
        "kani_proofs::proof_free_buf_guard_invariants": 6,
        "kani_proofs::proof_async_future_slot": 4,
    },
    "streams": {
        "kani_proofs::tbb_engine::proof_stream_wrong_handle_traps": 1,
        "kani_proofs::tbb_engine::proof_module_handle_publication": 2,
        "kani_proofs::tbb_engine::proof_stream_pull_factory": 2,
        "kani_proofs::tbb_engine::proof_stream_predicate_result": 3,
        "kani_proofs::tbb_engine::proof_worklist_keys_admitted_once": 3,
        "kani_proofs::tbb_engine::proof_stream_array_capture": 2,
        "kani_proofs::tbb_engine::proof_rt_handle_payload_roundtrip": 4,
        "kani_proofs::tbb_engine::proof_pool_slot_quota_and_sibling_decision": 5,
    },
    "finch-mir": {
        "verify::slot_contracts::proof_mir_predecessor_slot_update": 4,
        "verify::slot_contracts::proof_mir_slot_join_contract": 5,
        "kani_proofs::grants::proof_actor_grant": 4,
        "kani_proofs::grants::proof_grant_replacement": 3,
        "kani_proofs::grants::proof_grant_join": 3,
        "kani_proofs::grants::proof_grant_before_poll_or_call": 6,
        "kani_proofs::handoff::proof_handoff_verifier_suffix": 10,
        "kani_proofs::handoff::proof_handoff_sender_state": 6,
        "kani_proofs::handoff::proof_handoff_promotion_modes": 8,
        "kani_proofs::handoff::proof_handoff_barrier_order": 6,
        "kani_proofs::proof_cursor_call_escape": 5,
        "kani_proofs::proof_only_fixed_fields_can_be_borrowed": 5,
    },
    "finch-sema": {
        "module_loader::directory::contracts::proof_library_scope_difference": 3,
        "module_loader::directory::contracts::proof_directory_scope_contract": 5,
        "ownership::forwarding::proof_forwarded_moves": 6,
        "ownership::forwarding::proof_forwarded_move_contract": 5,
        "ownership::single_use::contracts::proof_forwarded_callback_limit": 5,
        "ownership::single_use::contracts::proof_callback_invocation_limit_contract": 5,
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
COVERS = re.compile(r"^ \*\* (\d+) of (\d+) cover properties satisfied(?: \((\d+) unreachable\))?$")


def require_summary(output, expected):
    """Reject partial or concatenated invocations, even with a zero exit status."""
    if re.search(r"^CBMC timed out\b", output, re.MULTILINE):
        raise ValueError("solver timeout")
    end = "Manual Harness Summary:\n" + expected
    if (output.splitlines().count("Manual Harness Summary:") != 1
            or re.findall(r"^Complete - .+$", output, re.MULTILINE) != [expected.splitlines()[-1]]
            or not output.rstrip().endswith(end)):
        raise ValueError(f"missing or inconsistent final summary, expected {end!r}")


def result_rows(name, output, verdict):
    """Require exactly one complete terse result in the expected order."""
    lines = output.splitlines()
    header = "VERIFICATION RESULT:"
    status = "VERIFICATION:- " + verdict
    if (lines.count(header) != 1
            or [s for s in lines if s.startswith("VERIFICATION:-")] != [status]):
        raise ValueError(f"{name} has no unique verification result")
    start, end = lines.index(header), lines.index(status)
    properties = [line for line in lines if line.lstrip().startswith("**")]
    if (start >= end or not 1 <= len(properties) <= 2
            or any(not start < i < end for i, line in enumerate(lines)
                   if line.lstrip().startswith("**"))
            or not CHECKS.fullmatch(properties[0])
            or (len(properties) == 2 and not COVERS.fullmatch(properties[1]))):
        raise ValueError(f"{name} has an unexpected result format")
    # A deliberate fault may make subsequent covers unreachable. Reject
    # inconsistent totals even for a counterexample with the right message.
    if len(properties) == 2:
        cover = COVERS.fullmatch(properties[1])
        reached, goals, excluded = (int(n or 0) for n in cover.groups())
        if goals == 0 or reached + excluded > goals:
            raise ValueError(f"{name} reports inconsistent cover counts")
    if verdict == "SUCCESSFUL" and any(s.startswith("Failed Checks:") for s in lines):
        raise ValueError(f"{name} reports failed checks")
    return properties


def check_harness(name, output, minimum=0):
    """Require a complete result, reachable checks and every reported cover."""
    properties = result_rows(name, output, "SUCCESSFUL")
    checks = CHECKS.fullmatch(properties[0])
    failures, total, unreachable = [int(n or 0) for n in checks.groups()]
    if failures or total <= unreachable:
        raise ValueError(f"{name} has failures or no reachable checks")
    goals = 0
    if len(properties) == 2:
        covers = COVERS.fullmatch(properties[1])
        reached, goals = map(int, covers.group(1, 2))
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
    require_summary(output, last)
    return len(runs), goals


if __name__ == "__main__":
    log, batch, *expected = sys.argv[1:]
    try:
        count, covers = validate(Path(log).read_text(), batch, expected)
    except ValueError as error:
        sys.exit(f"Kani gate failed for {batch} — {error}")
    print(f"Verified {batch} — harnesses {count}, cover goals reached {covers}")
