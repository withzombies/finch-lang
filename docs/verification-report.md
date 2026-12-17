# Formally Verifying Finch: What Kani, Miri, and an ARMv8-A Decoder Found and Fixed

Finch is a compiled native language with M:N green threads, deterministic bi-modal ARC, copy-on-write collections, structured concurrency, and direct C-ABI Rust interop. Building a runtime and compiler for a memory-safe language in Rust puts an unusual amount of trust in low-level code: tagged object headers, raw pointer arithmetic inside single-allocation hash tables, hand-written AArch64 context-switch assembly, lock-free parking state machines, FFI shims, and UTF-8/UTF-16 span math.

Passing unit tests and stress tests is not enough when one misaligned read, one `u32::MAX` edge case, or one pointer-provenance violation can silently corrupt memory or miscompile user code. This report documents the multi-layer verification stack we built across all **12 workspace crates**—combining **470 symbolic Kani harnesses** (including **73 direct CBMC 6.11.0 proofs** covering 100% of `finch-abi` and 100% of `finch-rt`'s `unsafe` code), **Miri under both Stacked Borrows and Tree Borrows**, a **4-layer AArch64 machine-code verifier**, a **mechanical 100% `unsafe`-to-Kani coverage gate**, and **workspace-wide panic/unwrap Clippy bans**—and catalogs **every real bug, undefined-behavior hazard, memory leak, integer overflow, and specification mismatch** those passes caught and fixed.

---

## 1. The Verification Architecture

Rather than relying on any single tool, Finch layers five orthogonal verification gates enforced by `./scripts/verify-unsafe.sh` and `cargo test --workspace`:

1. **Workspace-Wide Panic-Freedom (`Cargo.toml` Clippy Lints)**
   - Non-test compiler, runtime, ABI, LSP, formatter, and package-manager code denies `clippy::unwrap_used`, `clippy::expect_used`, `clippy::panic`, `clippy::todo`, `clippy::unimplemented`, and `clippy::unreachable`. Only language-specified fatal traps (such as checked arithmetic overflow or out-of-bounds traps) live in `crates/finch-rt/src/trap.rs`.
2. **100% Mechanical `unsafe`-to-Kani Coverage Gate (`crates/finch-rt/tests/unsafe_kani_coverage.rs`)**
   - Every non-test `unsafe` block, `unsafe fn`, `unsafe extern "C" fn`, and `unsafe impl` in `crates/finch-rt/src/**` (all **859** tagged sites across Slice A and Slice B) must carry both a `// SAFETY:` invariant comment and an adjacent `// KANI: proof_<name>` traceability tag referencing an actual `#[cfg_attr(kani, kani::proof)]` harness in `crates/finch-rt/src/kani_proofs/`.
   - `cargo test --workspace` mechanically scans `crates/finch-rt/src/**` and fails immediately if any new `unsafe` block is added without a matching Kani proof harness.
3. **Symbolic Bounded Model Checking with Kani 0.68.0 / CBMC 6.11.0 (470 Harnesses across All 12 Crates)**
   - All **12** workspace crates define a `kani-check` Cargo feature so every single `#[cfg_attr(kani, kani::proof)]` harness is type-checked by `rustc`, linted with `cargo clippy --features kani-check --all-targets -- -D warnings`, and smoke-executed under both native `cargo test` and Miri.
   - Real `cargo kani` (CBMC 6.11.0) symbolically verifies **73 harnesses** with **0 failures** across all of `finch-abi` (9/9), all **60** Slice A + Slice B `finch-rt` harnesses covering 100% of runtime `unsafe` code (60/60), and pure ABI/FFI/span kernels in `finch-codegen`, `finch-bindgen`, and `finch-diagnostics`.
4. **Miri Under Both Stacked Borrows and Tree Borrows**
   - `./scripts/verify-unsafe.sh` executes ABI, runtime, FFI shim, lexer, formatter, MIR, diagnostics, and LSP suites under `cargo +nightly miri test` with:
     - `-Zmiri-strict-provenance` (forbidding integer-to-pointer casts with fabricated provenance),
     - `-Zmiri-symbolic-alignment-check` (catching alignment violations even when an allocator happens to return an over-aligned address),
     - `-Zmiri-preemption-rate=0.05` (randomizing thread interleavings to expose concurrency races),
     - leak detection, under **both** Stacked Borrows and `-Zmiri-tree-borrows`.
5. **4-Layer AArch64 Assembly Verification (`crates/finch-rt/src/sched/asm_verify.rs`)**
   - Because CBMC and Miri cannot step inside raw `global_asm!` blocks, we built a panic-free safe Rust **32-bit ARMv8-A machine-code decoder and checked operational-semantics interpreter** covering all 40 instructions across `_finch_context_switch` (25 insns), `_finch_task_trampoline` (3 insns), and `_finch_call_on_stack` (12 insns):
     - **Layer A (Live Machine-Code Extraction):** On macOS arm64, reads the actual assembled `u32` words from the compiled function addresses in memory and asserts 1-to-1 equality with the canonical instruction sequences verified symbolically.
     - **Layer B (Symbolic CBMC + Miri Proofs):** 4 Kani harnesses (`2,893` CBMC checks, `0` failures) prove AAPCS64 callee-saved preservation (`x19..=x30`, `d8..=d15`, `sp % 16 == 0`), self-alias safety (`from == to`), trampoline entry and `brk #1` trap on unexpected return, and `_finch_call_on_stack` 16-byte stack alignment + frame-record chaining for *arbitrary* unaligned `native_stack_top` pointers and full caller-saved register clobbering.
     - **Layer C (Hardware 20-Register Clobber Torture Test):** Real inline-`asm!` tests on Apple Silicon load 20 distinct 64-bit canary values into `x19..=x28`, `d8..=d15`, `fp`, and `lr`, context-switch into a task that poisons every register, switch back, and verify bit-exact restoration (plus testing `finch_call_on_stack` with an unaligned `initial_sp - 7` pointer).
     - **Layer D (Static Archive Disassembly Gate):** `./scripts/verify-unsafe.sh` runs `nm -g` and `otool -tv` on `target/debug/libfinch_rt.a` to verify symbol visibility and exact emitted instructions.

---

## 2. Factoring a Green-Thread & ARC Runtime for Model Checking

Running real CBMC (`cargo kani`) on a systems runtime is very different from verifying toy pure functions. Early CBMC runs hit four concrete obstacles—and solving them made the production runtime cleaner, smaller, and easier to audit:

1. **Kani 0.68.0 ICEs on `std::sync::Once`, `Mutex`, `thread_local!`, and `stdout`.**
   - *Fix:* Factored `unsafe` pointer, header, hash-bucket, slice, and state-machine logic into small, pure, OS/lock/TLS-free `pub(crate) unsafe fn` production kernels (`rc_dec_step_kernel`, `weak_state_*`, `DestroyWorklist`, `alloc_*_buffer_raw`, `array_get_with_meta`, `dict_insert_with_meta`, `dict_get_with_meta`, `set_insert_with_meta`, `ParkInner`, `SlotTable`, `c_argv_entry`, `invoke_native_thunk_checked`, `c_path_bytes_to_str`, `c_buf_as_slice*`, `decode_service_factory_outcome_raw`). Kani verifies the **actual production `unsafe` functions directly**—not duplicated shadow models—while OS syscalls stay in thin 1-line edge wrappers.
2. **macOS `std::collections::HashMap` calls `CCRandomGenerateBytes` (unsupported foreign function in CBMC).**
   - *Fix:* Pure kernels accept explicit slices/fixed buffers or `BTreeMap`/linear tables, and `codec::escape_json_string` uses a deterministic hex lookup table rather than `format!`.
3. **Untyped heap function-pointer over-approximation.**
   - Loading a `fn` pointer back out of untyped heap metadata (`*dict_meta_ptr` / `*set_meta_ptr` / `*array_meta_ptr`) causes CBMC's points-to analysis to over-approximate it as *every* address-taken function in the crate—exploding state space by pulling SipHash and recursive ARC destructors into every probe iteration.
   - *Fix:* Extracted `array_get_with_meta`, `dict_insert_with_meta`, `dict_get_with_meta`, and `set_insert_with_meta` taking typed metadata arguments directly, letting CBMC verify all 24 Slice A production harnesses in under 2 minutes with zero ICEs.
4. **Keeping `global_asm!` out of CBMC while still proving the real assembly.**
   - *Fix:* Gated `global_asm!` blocks with `#[cfg(not(kani))]` (providing stubs for Kani/Miri) while `sched::asm_verify` decodes the real assembled `u32` words from memory on macOS arm64 and proves their exact operational semantics in CBMC.

---

## 3. Real Bugs, UB Hazards, Overflows, and Edge Cases Found & Fixed

Below is the complete ledger of real issues uncovered during our Kani, Miri, and verification passes—organized by category, with the exact harness or flag that caught each one and why conventional tests missed it.

### A. Real CBMC Symbolic Counterexamples

#### 1. `Span::merge` Broke Its Own Contract and Commutativity on Non-Canonical Dummy Spans
- **Where:** `crates/finch-diagnostics/src/span.rs:156-164`
- **Caught by:** Real `cargo kani -p finch-diagnostics --harness proof_span_new_len_and_merge_invariants` (CBMC 6.11.0, 0.83s)
- **Concrete CBMC counterexample:** `f1 = FileId(u32::MAX)` (`FileId::DUMMY`), `a0 = 0`, `a1 = u32::MAX` (`span_a = Span { file: FileId::DUMMY, start: 0, end: u32::MAX }`)
- **What went wrong:** `Span::merge`'s docstring promised *"If both are dummy, returns `Some(Span::DUMMY)`"*, but the implementation checked `self.is_dummy()` first:
  ```rust
  // Before (buggy):
  pub const fn merge(self, other: Self) -> Option<Self> {
      if self.is_dummy() { return Some(other); }
      if other.is_dummy() { return Some(self); }
      ...
  }
  ```
  When `span_a` had `FileId::DUMMY` with non-zero offsets, `Span::DUMMY.merge(span_a)` returned `Some(span_a)` while `span_a.merge(Span::DUMMY)` returned `Some(Span::DUMMY)`—violating both the documented canonical collapse and commutativity (`a.merge(b) == b.merge(a)`).
- **Fix:** Check `if self.is_dummy() && other.is_dummy() { return Some(Self::DUMMY); }` first. Re-verified across all `2^192` `(Span, Span)` pairs (`0 of 79 failed`).
- **Why ordinary tests missed it:** Hand-written tests always construct dummy spans using the `Span::DUMMY` constant (`0..0`), never `Span::new(FileId::DUMMY, 0, u32::MAX)`.

#### 2. Integer-Overflow UB in Guarded-Stack `align_up`
- **Where:** `crates/finch-rt/src/sched/stack.rs:45-48`
- **Caught by:** `finch_rt::kani_proofs::sched::proof_guarded_stack_layout_and_alignment` (CBMC 6.11.0)
- **Concrete counterexample:** Any `requested_usable_bytes > usize::MAX - (page_size - 1)`
- **What went wrong:** `const fn align_up(size: usize, page_size: usize) -> usize` computed `(size + mask) & !mask`, overflowing `usize` *before* reaching the downstream `checked_add(guard_size)` check.
- **Fix:** Replaced with `checked_align_up` and `compute_guarded_stack_layout`, returning `io::ErrorKind::InvalidInput` cleanly on overflow; proven overflow-free over all `usize` in CBMC.
- **Why ordinary tests missed it:** Stack allocation tests only pass realistic stack sizes (`64 KiB`–`8 MiB`).

#### 3. Unchecked Outcome-Buffer Sizing / Potential Out-of-Bounds Read in `rt_service_serve_closure`
- **Where:** `crates/finch-rt/src/sync/service.rs:1184, 1196, 1215`
- **Caught by:** `finch_rt::kani_proofs::scope_and_sync::proof_service_outcome_buffer_and_out_ptr_bounds` (CBMC 6.11.0)
- **Counterexample:** Any service factory `Result<State, E>` where `payload_offset + err_buf_size > result_size`
- **What went wrong:** The stack/heap outcome buffer allocated `(16 + result_size.max(8)).div_ceil(8) + 2` words without accounting for `payload_offset + err_buf_size.max(size_of::<usize>())`, allowing `outcome_ptr.add(16 + payload_offset)` to read/copy past the allocated words.
- **Fix:** Sized via `outcome_buffer_words` using `result_size.max(payload_offset.saturating_add(err_buf_size.max(size_of::<usize>())))` and extracted `decode_service_factory_outcome_raw`; verified in-bounds across symbolic sizes in CBMC.
- **Why ordinary tests missed it:** Existing service tests used small error payloads fitting inside `result_size`.

#### 4. Silent Bucket-Count Truncation & `next_power_of_two()` Overflow in `Dictionary` & `Set`
- **Where:** `crates/finch-rt/src/collections/dict.rs:138-142`, `crates/finch-rt/src/collections/set.rs:115-118`
- **Caught by:** Kani capacity modeling (`proof_dict_capacity_load_factor_and_layout`, `proof_set_capacity_and_layout_invariants`, and `mega_collections_cow::proof_map_checked_capacity_power_of_two_and_load_bound`)
- **Counterexample:** Any `entries > usize::MAX / 4` (e.g., `entries = (usize::MAX / 4) + 1`)
- **What went wrong:**
  ```rust
  // Before (buggy):
  let min_cap = entries.saturating_mul(4).saturating_add(2) / 3;
  min_cap.next_power_of_two().max(MIN_CAP)
  ```
  `saturating_mul(4)` clamped at `usize::MAX`, `/ 3` yielded `usize::MAX / 3`, and `.next_power_of_two()` returned `0x8000_0000_0000_0000`—silently returning a table capacity **smaller than `entries`** (or panicking on overflow in `next_power_of_two` for values `> 1 << 63`).
- **Fix:** Replaced with `checked_capacity_for_entries` / `checked_capacity_for_elements` using `checked_mul(4)?.checked_add(2)? / 3` and `checked_next_power_of_two()` (aborting cleanly on impossible allocation sizes), proven across all `0..=usize::MAX` in CBMC.
- **Why ordinary tests missed it:** No unit test can allocate `usize::MAX / 4` hash-table entries on a real machine.

#### 5. Workspace Dependency DAG Silently Accepted Unknown Roots and Dangling Edges
- **Where:** `crates/finch-pkg/src/workspace.rs:824-841`
- **Caught by:** `finch_pkg::kani_proofs::proof_dag_unknown_root_returns_error`
- **Counterexample:** `compute_topo_order(&BTreeMap::new(), "missing_pkg", false)`
- **What went wrong:** `DfsCtx::visit` wrote `if let Some(pkg) = self.packages.get(name)` and then unconditionally marked `name` visited and pushed `"missing_pkg"` onto `self.order`, returning `Ok(vec!["missing_pkg"])` instead of an error.
- **Fix:** Changed to `let Some(pkg) = self.packages.get(name) else { return Err(WorkspaceError::UnknownPackage { name, available }); };`.
- **Why ordinary tests missed it:** Integration tests always loaded manifests that already validated member existence earlier in the pipeline.

---

### B. Memory Leaks, Null-Pointer UB, and FFI Shim Hardening (Miri & C-ABI Audits)

#### 6. Two Real Heap Memory Leaks on Null Out-Pointers in `finch-rt` Codec C-ABI
- **Where:** `crates/finch-rt/src/codec.rs:928` (`finish_parse`) and `crates/finch-rt/src/codec.rs:1088` (`rt_codec_dec_string`)
- **Caught by:** C-ABI null-pointer audit + Miri leak detection (`miri_ffi_and_core_io_c_abi_null_and_empty_edge_cases`)
- **What went wrong:** Both functions heap-allocated their output (`Box::into_raw(Box::new(RtCodecHandle { ... }))` and `alloc_finch_str(s)`) **before** checking `if !out_dec.is_null()` / `if !out_val.is_null()`. Passing a null out-pointer silently leaked the allocation every time.
- **Fix:** Moved both allocations inside the non-null guard and added Miri regression tests under Stacked and Tree Borrows.

#### 7. Missing Null-Pointer Guard Before `slice::from_raw_parts` in `read_finch_string`
- **Where:** `crates/finch-rt/src/io/finch_io.rs:38-40`
- **Caught by:** `finch_rt::kani_proofs::ffi_and_io::proof_finch_io_string_and_error_encoding`
- **What went wrong:** Passed `rt_string_bytes_ptr(handle)` directly to `slice::from_raw_parts(ptr, len)` without checking `ptr.is_null()`—instant UB in Rust even when `len == 0`.
- **Fix:** Guarded with `if ptr.is_null() { return String::new(); }` before creating the slice.

#### 8. Generated Rust FFI Shim UB Guards (`finch-bindgen`)
- **Where:** `crates/finch-bindgen/src/shim_gen.rs`
- **Caught by:** Miri Stacked & Tree Borrows (`crates/finch-bindgen/tests/miri_ffi_shims.rs`) + Kani `proof_ffi_slice_parts_guard_invariants` & `proof_free_buf_guard_invariants`
- **What was hardened:**
  - Added `len > isize::MAX as usize` guard in generated `__finch_bytes_from_parts` (in addition to `len == 0` / null-pointer protection).
  - Added `len > cap || cap > isize::MAX as usize` guard before `Vec::from_raw_parts` in generated `free_buf`.
  - Added `.is_aligned()` checks before pointer dereference/write in `drop_shim`, `drop_hook`, `&self`/`&mut self`/`self` receivers, opaque handle parameters, and out-pointers.
  - Extracted `len` and `cap` *before* calling `md.as_mut_ptr()` in `__finch_into_owned_buf` to avoid Stacked Borrows tag invalidation of the data pointer.

---

### C. Strict Provenance & Stacked Borrows Violations (Miri)

#### 9. Narrowed Field Provenance on `BufferHeader` Trailing Payload (`799c676`)
- **Where:** `crates/finch-abi/src/header.rs:535`
- **Caught by:** Miri (`-Zmiri-strict-provenance`)
- **What went wrong:** Taking `addr_of_mut!(inline.header)` narrowed pointer provenance strictly to the `BufferHeader` field, making subsequent pointer arithmetic into the trailing `elems` payload UB under Stacked Borrows.
- **Fix:** Derived the header pointer from the whole allocation (`addr_of_mut!(inline).cast::<BufferHeader>()`) matching heap-allocated `BufferHeader` buffers.

#### 10. Pointer-to-Integer Provenance Laundering in Cycle Collector, Codecs, and Tests
- **Where:** `crates/finch-rt/src/arc/cycles.rs` (`799c676`), `crates/finch-rt/src/codec.rs` (`799c676`), `crates/finch-rt/tests/sync_and_scopes.rs:631-2434` (`#198`), `crates/finch-rt/src/kani_proofs/scope_and_sync.rs:643-665` (`#198`)
- **Caught by:** Miri (`-Zmiri-strict-provenance -Zmiri-symbolic-alignment-check`)
- **What went wrong & fixes:**
  - Replaced `ptr as usize` map keys with `.addr()` across `TaskSuspectList` and Bacon–Rajan trial deletion so provenance is never exposed unnecessarily.
  - Wrapped heap-allocated child `RtCodecHandle` pointers in `OwnedCodecHandle(*mut RtCodecHandle)` rather than round-tripping through `usize`.
  - Replaced dummy sentinel casts (`41 as *mut u8`) in `sync_and_scopes.rs` with `std::ptr::without_provenance_mut(...)`.
  - Fixed a Stacked Borrows re-borrow invalidation in `scope_and_sync.rs` where caching `addr_of_mut!(err_kind)` across a direct write `err_kind = 0;` invalidated the raw pointer's borrow tag.

---

### D. Frontend, Lexer, LSP, and Sema Bugs Found by Symbolic Proofs & Audits

#### 11. Overlapping Token Spans on Interpolated Multiline Strings
- **Where:** `crates/finch-syntax/src/lexer/strings.rs:465`
- **Caught by:** `finch_syntax::kani_proofs::proof_lex_all_spans_monotonic_non_overlapping`
- **Counterexample:** `"""\na\(x)\n"""`
- **What went wrong:** `lex_multiline_string` pushed `(open_end, close_start)`—the *entire* multiline string body span—onto every `RawPart::Text`, so `StringSegment("a")` spanned `4..10` while the following `InterpStart` started at `5..7`, violating monotonic non-overlapping token spans (`prev.end <= next.start`).
- **Fix:** Tracked exact `seg_start` across each `RawPart::Text` (`(seg_start, esc_start)` before interpolations and `(seg_start, close_start)` after the last interpolation). Removed the multiline exemption from all lexer Kani proofs and added `proof_lex_multiline_interp_spans_and_multibyte_e0005_boundary`.

#### 12. Mid-UTF-8-Codepoint Diagnostic Span on Under-Indented Multibyte Multiline Strings
- **Where:** `crates/finch-syntax/src/lexer/strings.rs:444`
- **Caught by:** Formalizing UTF-8 char-boundary span invariants in `finch_syntax::kani_proofs`
- **Counterexample:** `"""\né\n    """` or `"""\n🦀\n    """`
- **What went wrong:** `line.byte_start + line.leading_ws.len().max(1)` computed `byte_start + 1` whenever `leading_ws` was empty—landing right in the middle of a 2-, 3-, or 4-byte UTF-8 character for `E0005`'s primary diagnostic label.
- **Fix:** When `leading_ws` is empty, advance by `ch.len_utf8()` of the first character at `line.byte_start`, guaranteeing every `E0005` label lands on valid UTF-8 char boundaries.

#### 13. Lone `\r` at EOF Divergence in LSP UTF-16 Position Mapping
- **Where:** `crates/finch-lsp/src/position.rs`
- **Caught by:** `finch_lsp::kani_proofs::proof_utf16_to_byte_pos_equivalence_and_round_trip`
- **Counterexample:** Source text ending in a lone `'\r'` without a following `'\n'`
- **What went wrong:** `utf16_pos_to_byte_offset_str` stripped a trailing `'\r'` even when not paired with `'\n'`, diverging from `SourceFile::line_range` and causing off-by-one cursor positions on bare-CR lines.
- **Fix:** Strip `'\r'` strictly as part of `\r\n`, preserving exact agreement with `SourceFile::line_range`.

#### 14. `E0337` Instead of `E0214` on Unimported Stdlib Static Calls
- **Where:** `crates/finch-sema/src/infer.rs:4331`
- **Caught by:** Unified stdlib semantic audit (`stdlib_typecheck.rs`)
- **Counterexample:** Calling `time.Duration.seconds(5)` without `import time`
- **What went wrong:** The unimported-module diagnostic only matched single-segment `Ident` receivers, missing `FieldAccess { receiver: Ident("time"), field: "Duration" }` and reporting a confusing `E0337: cannot find value 'time'` instead of `E0214: module 'time' is not imported`.
- **Fix:** Extended receiver inspection to recognize nested module-qualified type calls cleanly.

#### 15. LSP & Parser Invariant Bugs Caught by the Comprehensive 115-Test LSP Matrix & Kani Proofs
- **Where:** `crates/finch-lsp/src/workspace.rs`, `crates/finch-lsp/src/analysis/{goto.rs,mod.rs}`, `crates/finch-syntax/src/parser/expr.rs:35,444`
- **Caught by:** `finch_lsp::kani_proofs` (3 new workspace/discovery harnesses) + `lsp_features_comprehensive.rs`, `lsp_incremental_and_recovery.rs`, `project_discovery_matrix.rs`, and `repo_every_finch_file_e2e.rs`
- **What went wrong & fixes:**
  - **Manifestless script isolation & discovery boundaries (`workspace.rs`):** Manifestless multi-entrypoint directories (e.g., `examples/`) previously merged all standalone scripts into one `"main"` module and descended into nested `finch.toml`/`Cargo.toml` sub-packages. Replaced with bounded AST-aware classification (`SingleFile` vs `Directory` vs `ManifestStandalone`) and locked down by 3 new symbolic Kani proofs (`proof_manifestless_dir_classification_invariants`, `proof_manifest_file_scope_never_drops_outside_src_or_bin`, `proof_subdir_ignore_and_import_climb_predicates`) plus a repo-wide e2e test verifying 0 diagnostics across all 32 `.finch` files under `examples/**` and `stdlib/**`.
  - **Multi-ancestor path canonicalization for unsaved overlays (`workspace.rs`):** On macOS (`/var` -> `/private/var`), opening an unsaved file inside a not-yet-created subdirectory (`src/helpers/extra.finch`) failed `strip_prefix` because `canonical_or_normalized` only canonicalized 1 parent level. Fixed to walk up arbitrary ancestors to the deepest existing directory.
  - **Non-existent root URI & symlink directory crawl guard (`workspace.rs`):** Hover/query requests on a non-existent root-level URI (`file:///nonexistent_virtual_file.finch`) previously fell back to `PackageRootKey::Directory { root_dir: "/" }` and recursively crawled the filesystem root. Guarded `snapshot_for_uri` against un-opened non-existent URIs, forbade classifying filesystem roots (`parent.is_none()`) as multi-file package directories, switched bounded directory traversal to `entry.file_type()` (avoiding symlink cycles), and capped recursion depth & visited directories.
  - **Local reference `includeDeclaration: false` & LHS reassignment writes (`analysis/goto.rs`):** `collect_local_refs_in_stmt` unconditionally emitted pattern binding declarations even when `includeDeclaration: false`, while `collect_local_in_assign_target` skipped `HirAssignTarget::Local(id)` writes (`acc = acc + 1`). Fixed both so `references` respects `includeDeclaration` for all locals and reports every LHS local write as `DocumentHighlightKind::Write`.
  - **Parser swallowing `///` doc comments after field defaults (`finch-syntax/src/parser/expr.rs`):** `parse_expr_bp` and `parse_postfix` called `skip_stray_doc_comments()` before deciding whether the expression continued, discarding `///` doc comments on a member declared immediately after a default-valued field (`pub let y: Int = 0`). Fixed by restoring the token cursor if no postfix or infix continuation follows.
  - **Complete unified stdlib module list (`analysis/mod.rs`):** Expanded `STDLIB_MODULES` to all 11 unified stdlib modules and added `import ` module-name completion.

#### 16. Permanent Regression Proofs Locked Into Kani
In addition to new findings, we encoded symbolic Kani regression proofs locking down earlier critical runtime fixes so they can never regress:
- **CoW 70 TB OOM Capacity Explosion:** `mega_collections_cow::proof_array_cow_shared_spare_capacity_no_2x_explosion` proves that pushing into a shared `Array` with spare capacity (`strong > 1 && len < cap`) clones at exact capacity `cap` rather than doubling exponentially.
- **Scope Normal-Drain Unstarted-Task Cancellation (`f234523`):** `mega_sched_arm64::proof_scope_drain_regression_f234523_unstarted_tasks` proves that normal scope exit waits for spawned tasks without erroneously marking unstarted tasks cancelled.
- **Mechanical Coverage Gate Self-Test:** On its very first run, `crates/finch-rt/tests/unsafe_kani_coverage.rs` immediately caught a missing `// KANI:` tag on a newly factored `dict_get_with_meta` function (`dict.rs:606`), proving the enforcement mechanism works automatically.

---

## 4. Crate-by-Crate Verification Ledger

| Crate | `#[cfg_attr(kani, kani::proof)]` Harnesses | Real CBMC (`cargo kani`) in Gate | Miri Stacked / Tree Borrows | Notes |
| :--- | :---: | :---: | :---: | :--- |
| `finch-abi` | **9** | **9 / 9 PASS** | Stacked + Tree PASS | 3-bit tags, `RcMode`, `BufferHeader`, `OutcomeHeader`, `ExistentialBox`, `WitnessTable` |
| `finch-rt` | **202** (24 Slice A + 36 Slice B + 142 `mega_*`) | **60 / 60 PASS** (100% of `unsafe` sites) | Stacked + Tree PASS | 859/859 `unsafe` sites tagged; 4-layer AArch64 `asm_verify` (2,893 CBMC checks, 40/40 live opcodes, 20-reg clobber test) |
| `finch-diagnostics` | **3** | **1 / 1 PASS** (pure span kernel) | Stacked PASS | Caught & fixed real `Span::merge` dummy commutativity bug |
| `finch-syntax` | **57** | `kani-check` + Miri smoke | Stacked PASS | Caught & fixed multiline interpolated span overlap & multibyte `E0005` UTF-8 boundary |
| `finch-fmt` | **40** | `kani-check` + Miri smoke | Stacked PASS | Scanner losslessness, formatter idempotence, token-stream equivalence |
| `finch-sema` | **56** | `kani-check` smoke | — | Type algebra, labels, `Send`/cycle lattice, `sending`, definite init, `onExit`, exhaustiveness |
| `finch-mir` | **36** | `kani-check` + Miri smoke | Stacked PASS | CFG/RPO, ARC install-before-release, `sending` zeroing, SROA, 3-exit calls |
| `finch-codegen` | **4** | **1 / 1 PASS** (`align_up` kernel) | — | Alignment, multi-field struct, tagged enum, 3-exit `OutcomeHeader` layouts |
| `finch-bindgen` | **4** | **2 / 2 PASS** (FFI slice & `free_buf` guards) | Stacked + Tree PASS (`miri_ffi_shims`) | Hardened generated `unsafe extern "C"` shims against null/overflow/misalignment |
| `finch-lsp` | **7** | `kani-check` + Miri smoke | Stacked PASS | Caught & fixed lone-`\r` UTF-16 divergence, RFC 8089 `file:/` URI safety, standalone/manifest discovery invariants, local ref/write & parser doc bugs |
| `finch-pkg` | **26** | `kani-check` smoke | — | Caught & fixed `compute_topo_order` unknown-root / dangling-edge bug |
| `finchc` | **26** | `kani-check` smoke | — | `.meta` cache invalidation, `doctest` fence/hidden-line unwrapper, CLI totality |
| **Total** | **470** | **73 / 73 CBMC PASS** | **All suites 0 UB / 0 leaks** | **12 / 12 crates compile-checked & Clippy-clean under `--features kani-check`** |

---

## 5. Reproducing Every Check Locally

Run the complete workspace verification suite from the repository root:

```sh
# 1. Formatting, Clippy (zero panics/unwraps/expects), and full workspace tests
#    (includes unsafe_kani_coverage + user_book_doctests across all 29 guide chapters)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 2. Full 5-stage unsafe verification gate:
#    Stage 1: Native tests + 100% finch-rt unsafe_kani_coverage + all 12 crates kani-check Clippy/smoke
#    Stage 2: macOS arm64 nm + otool -tv disassembly + live 40-insn opcode check + 20-reg clobber test
#    Stage 3: Miri Stacked Borrows (strict provenance + symbolic alignment + preemption)
#    Stage 4: Miri Tree Borrows (strict provenance + symbolic alignment + preemption)
#    Stage 5: Real cargo kani (CBMC 6.11.0) across ABI, all 60 finch-rt unsafe harnesses, and pure kernels
./scripts/verify-unsafe.sh

# 3. Run individual Kani harnesses directly with CBMC
cargo kani -p finch-abi
cargo kani -p finch-rt --harness 'kani_proofs::sched::proof_asm_'
cargo kani -p finch-diagnostics --harness proof_span_new_len_and_merge_invariants
```
