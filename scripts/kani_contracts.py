"""Check that the successful Kani runs actually proved the named contracts.

Kani's text report uses the same name for an ordinary proof and a proof of
a function contract. Check the compiler metadata as well. Use a fresh target
per run, as in verify-kani.sh, so no other checkout can supply a proof.
"""

from pathlib import Path
import json
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_results import REQUIRED

# Proof names as reported by the solver, paired with target_fn as resolved
# from the proof_for_contract attribute in Kani 0.68. A renamed target needs
# review even if the test function keeps its old name.
DIRECT = {
    "finch-abi": {"kani_proofs::proof_buffer_dimensions": "crate::header::buffer_dimensions"},
    "finch-bindgen": {
        "kani_proofs::proof_ffi_slice_parts_guard_invariants": "classify_ffi_slice_parts",
        "kani_proofs::proof_free_buf_guard_invariants": "classify_free_buf_args",
    },
    "finch-codegen": {
        "kani_proofs::proof_native_alignment": "align_up",
        "kani_proofs::proof_forwarded_outcome_contract": "crate::abi::forwarded_ranges",
    },
    "finch-diagnostics": {"kani_proofs::proof_span_construction": "Span::new"},
    # Scans with the lexer of finch-syntax, where the contracts are.
    "finch-fmt": {},
    "finch-interp": {
        "heap::budget::proofs::proof_interp_charge_contract": "crate::heap::budget::charged",
    },
    "finch-lint": {"fixes::contracts::proof_edit_span_contract": "crate::fixes::classify_edit"},
    "finch-lsp": {"contracts::proof_line_column_contract": "crate::position::after_scalar"},
    "finch-mir": {"verify::slot_contracts::proof_mir_slot_join_contract": "crate::verify::SlotState::join"},
    # Changes a checked program, with no unsafe code.
    "finch-mutate": {},
    # Its directory rule and the contract of it are in finch-sema.
    "finch-pkg": {},
    # Reads manifests and lock files, with no unsafe code.
    "finch-project": {},
    "finch-rt": {
        "kani_proofs::task_contracts::proof_first_dispatch_contract": "crate::sched::task::fill_once",
        "kani_proofs::task_contracts::proof_new_task_worker_contract": "crate::sched::worker::spread::may_start",
        "kani_proofs::task_contracts::proof_leave_task_contract": "crate::sched::worker::spread::leaves_to",
        "kani_proofs::task_contracts::proof_child_claim_contract": "crate::scope::claim::take_child",
        "kani_proofs::task_contracts::proof_held_signal_contract": "crate::sync::hold::acts",
        "kani_proofs::task_contracts::proof_hold_reach_contract": "crate::sync::hold::reaches",
        "kani_proofs::task_contracts::proof_wait_cycle_verdict_contract": "crate::sync::actor::waits::verdict::decide",
        "kani_proofs::task_contracts::proof_stack_extension_contract": "crate::sched::segments::extend",
        "kani_proofs::task_contracts::proof_segment_size_contract": "crate::sched::segments::segment_size",
        "kani_proofs::task_contracts::proof_child_admission_contract": "crate::scope::admission::admit",
        "kani_proofs::task_contracts::proof_task_nesting_contract": "crate::scope::nesting::step",
        "kani_proofs::uring::proof_file_admission": "crate::io::file::lease::admit",
        "kani_proofs::uring::proof_descriptor_ownership": "crate::io::descriptor::take_new",
        "kani_proofs::codec_handles::proof_codec_list_bounds": "crate::codec::indexed",
        "kani_proofs::string::proof_string_growth_contract": "crate::collections::string::grown_capacity",
        "kani_proofs::string::proof_string_layout_contract": "crate::collections::string::string_buffer_layout",
        "kani_proofs::string::proof_string_slice_contract": "crate::collections::string::validate_utf8_slice_range",
        "kani_proofs::ffi_and_io::proof_socket_address_contract": "crate::io::socket::native::connect_address",
        "kani_proofs::array::edit::proof_insertion_index_contract": "crate::collections::array_edit::insertion_index",
        "kani_proofs::array_claims::proof_array_chunk_contract": "crate::collections::array_par::chunk_range",
        "kani_proofs::actor_edges::proof_actor_edges_count_contract": "crate::arc::actors::exclusively_internal",
        "kani_proofs::retire::proof_retire_pin_contract": "crate::arc::retire::reserve_teardown",
        "kani_proofs::foreign_slots::proof_foreign_destination_contract": "crate::ffi::output_slot",
        "kani_proofs::array_output::proof_array_output_contract": "crate::stream::pipe::write_array_result",
        "kani_proofs::storage::proof_buffer_storage_contract": "crate::collections::storage::for_descriptor",
        "kani_proofs::weak::proof_weak_invalidation": "crate::arc::weak::weak_state_invalidate",
    },
    "finch-runtime": {"kani_proofs::proof_callback_key_transition": "next_key"},
    "finch-sema": {
        "module_loader::directory::contracts::proof_directory_scope_contract":
            "crate::module_loader::directory::include_source_dir",
        "ownership::forwarding::proof_forwarded_move_contract": "crate::ownership::merge_requirement",
        "ownership::single_use::contracts::proof_callback_invocation_limit_contract":
            "crate::ownership::single_use::limit",
    },
    "finch-syntax": {
        "lexer::contracts::proof_cursor_byte_offset": "super::cursor::Cursor::peek_byte_at",
        "lexer::contracts::proof_closing_hashes": "super::strings::has_hashes",
        "lexer::contracts::proof_closing_hashes_of_three_quotes": "super::strings::has_hashes",
    },
    # Runs only in build scripts, has no unsafe code and is tested in full.
    "finch-stamp": {},
    # Two attributes that return their input. The generator is a test.
    "finch-exports": {},
    "finch-text": {"contracts::proof_grouped_len": "super::grouped_len"},
    "finchc": {"doctest::fence::proof_fence_end": "fence_end"},
}

# These raw entry points have preconditions checked where a harness calls
# them. They do not establish ownership or satisfy a postcondition by
# themselves. Pin the presence of the contracts without counting them as
# independently verified implementations.
CALLER_CHECKS = {
    "finch-abi": {"descriptor::WitnessTable::method_ptr", "header::ObjHeader::desc"},
    "finch-bindgen": {
        "kani_proofs::__finch_future::frame",
        "kani_proofs::__finch_future::poll",
        "kani_proofs::__finch_future_slot::visit",
        "kani_proofs::shims::handles::exclusive",
        "kani_proofs::shims::handles::payload",
        "kani_proofs::shims::handles::release",
        "kani_proofs::shims::handles::shared",
        "kani_proofs::shims::handles::take",
        "kani_proofs::shims::output::optional",
        "kani_proofs::shims::output::write",
        "kani_proofs::shims::owned_buf::reclaim",
        "kani_proofs::shims::spans::bytes",
        "kani_proofs::shims::spans::text",
    },
    "finch-rt": {
        "collections::string::append_to_unique",
        "collections::string::rt_string_byte_offset_of",
        "collections::string::rt_string_concat",
        "collections::string::rt_string_from_utf8",
        "collections::string::rt_string_from_utf8_array",
        "collections::string::rt_string_next_cluster",
        "collections::string::rt_string_slice_utf8",
        "ffi::buffer::write_out_slot",
        "ffi::buffer::write_out_slot_with",
        "collections::pin::FfiBorrowGuard::<'owner>::pin",
        "collections::pin::rt_buffer_borrow_pin",
        "collections::pin::rt_buffer_borrow_unpin",
        "stream::pipe::ArrayBuilder::push",
        "stream::pipe::finish_array",
        "codec::decoder",
        "codec::publish_parse",
        "codec::rt_codec_dec_free",
        "arc::publication::publish",
        "arc::actors::search::Search::read_fields",
        "arc::obj_claim::Claim::<ACYCLIC>::take",
        "arc::header::rt_alloc_obj",
        "arc::header::rt_dealloc_obj",
        "arc::header::rc_dec_step_kernel",
        "arc::header::rt_rc_inc",
        "arc::retire::retire",
        "arc::rt_handle::module_handle",
        "arc::rt_handle::OwnedHandle::retain",
        "arc::weak::install_claim",
        "arc::weak::invalidate_weak_for_inner",
        "arc::weak::release_control_block",
        "arc::weak::rt_weak_clear",
        "arc::weak::rt_weak_destroy",
        "arc::weak::rt_weak_load",
        "arc::weak::rt_weak_store",
        "arc::weak::weak_slot_replace",
        "arc::weak::weak_state_try_upgrade",
        "arc::destroy::destroy_object_hooks_and_free",
        "arc::destroy::destroy_object_hooks_and_free_with_visitor",
        "arc::destroy::destroy_single_object",
        "stream::thunk::Closure::<F>::from_owned",
    },
}


def check_crate(package, checked, records):
    batch = "runtime" if package == "finch-rt" else package
    expected = DIRECT[package]
    proved = {}
    registered = set()
    for record in records:
        if record["crate_name"] != package.replace("-", "_"):
            continue
        for proof in record["proof_harnesses"]:
            name = proof["pretty_name"]
            kind = proof["attributes"]["kind"]
            if not isinstance(kind, dict) or "ProofForContract" not in kind:
                continue
            target = kind["ProofForContract"]["target_fn"]
            if not (proof.get("contract") or {}).get("contracted_function_name"):
                raise ValueError(f"no compiled contract for {package} {name}")
            if name in proved and proved[name] != target:
                raise ValueError(f"conflicting targets for {package} {name}")
            proved[name] = target
        registered.update(item["function"] for item in record["contracted_functions"])
    if proved != expected:
        raise ValueError(f"{package} contract proofs differ {sorted(proved.items() ^ expected.items())}")
    for name in expected:
        if name not in checked or REQUIRED.get(batch, {}).get(name, 0) < 1:
            raise ValueError(f"{package} missing solver result or required cover for {name}")
    missing = CALLER_CHECKS.get(package, set()) - registered
    if missing:
        raise ValueError(f"{package} missing caller checks {sorted(missing)}")


def audit(work, group):
    packages = set(DIRECT)
    if group == "runtime":
        packages = {"finch-rt"}
    elif group == "compiler":
        packages.remove("finch-rt")
    elif group != "all":
        raise ValueError(f"unexpected contract group {group}")
    checked = {p: set() for p in packages}
    for line in (work / "checked.tsv").read_text().splitlines():
        batch, proof = line.split("\t")
        package = "finch-rt" if batch == "runtime" else batch
        if package in packages:
            checked[package].add(proof)
    records = [json.loads(path.read_bytes()) for path in
               (work / "target").rglob("*.kani-metadata.json")]
    for package in sorted(packages):
        check_crate(package, checked[package], records)
    return (len(packages), sum(len(DIRECT[p]) for p in packages),
            sum(len(CALLER_CHECKS.get(p, ())) for p in packages))


if __name__ == "__main__":
    try:
        packages, proofs, checks = audit(Path(sys.argv[1]), sys.argv[2])
    except (KeyError, OSError, TypeError, ValueError) as error:
        sys.exit(f"Kani contract inventory failed — {error}")
    print(f"Verified {proofs} direct contract proofs across {packages} crates. "
          f"Another {checks} functions check their callers.")
