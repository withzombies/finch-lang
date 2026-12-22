# How to check the Finch RFCs with Kani and native tests

**Status** — The [feature RFCs](rfcs/closed/standard-library-gaps.md#related-proposals)
are implemented. Read the [guide](../guide/src/SUMMARY.md) for current syntax.
The reproducers describe problems observed in the original audit at
`1a4f209`. A passing design model and a passing test of generated code
answer different questions.

## Where to start

- Run `cargo test --workspace` for compiler diagnostics, generated programs,
  real files, child processes, sockets, actors and the standard library.
- Run `./scripts/verify-unsafe.sh` for runtime tag checks, native
  switch checks, Miri under both borrow models and selected Kani proofs.
  These include the storage rules for actors and classes, variadic labels,
  noncopyable fields, cursor cleanup and mutex handoff.
  Check the solver summary. A `kani-check` build alone
  only type-checks the harnesses and runs deterministic smoke inputs.
- Use the [separate model checks](#run-the-design-checks) to explore the
  original bounded algorithms. They do not drive the runtime.

## Filesystem implementation checks

`proof_fs_copy_identity` checks the source/destination identity predicate
over all pairs of device and inode numbers. `proof_fs_root_components`
checks the actual component validator on every sequence of zero through
five bytes. The proof includes `a/../b`, embedded NULs and empty
components. Neither models pathname resolution in the kernel.

The [filesystem runtime tests](../crates/finch-rt/src/batteries_sys/fs_rt/tree.rs)
use real directories and inject cross-device errors and changes after
publication. [Writer tests](../crates/finch-rt/src/batteries_sys/fs_rt/writers.rs)
exercise failed writes, failed closes, cancellation cleanup and competing
names. The [Finch tests](../stdlib/fs/fs.finch) run the same copy, move,
walk and rooted-write examples against both backends.

The [archiver failure check](../examples/web_archiver/check_failures.py)
runs a compiled Finch program against an incomplete HTTP response, an
oversized download and a file size limit. It inspects both the output
directory and SQLite. Run it with the [archiver instructions](../guide/src/projects/website-archiver.md#checking-failed-downloads).

## What a passing proof tells us

Take `cat missing | wc -c`. The second program prints zero. Did the
first program actually read an empty file, or did it fail to open one?
A test with real children exposes the difference. A bounded proof can
check that a proposed success rule keeps **every** failed stage visible,
even when the children finish in a different order.

Use three kinds of evidence together.

1. **A native reproducer** runs Finch through the compiler, runtime and
   OS. It catches bad generated code, ownership mistakes and missing
   events. A current example can pass precisely because it demonstrates
   the old behavior. Change its expectation when landing a fix.
2. **A production proof** calls a Rust function used by Finch. Kani
   varies inputs within the stated bounds and looks for a failed
   assertion or an invalid operation. Run Miri too for invalid accesses,
   aliasing and cleanup on the tested paths.
3. **A design check** tries an algorithm before it ships. The
   [executable appendix](#run-the-design-checks) contains 19 such checks.
   All 19 passed with Kani 0.68.0 and CBMC 6.11.0. All 32 `cover!`
   conditions were reachable. These are Rust examples of the proposed
   rules. They cannot establish that a Finch binary implements them.

Call the actual production kernel from the proof whenever possible.
Keep an independent expected result. For code written in Finch, run the
same cases as native tests in debug and release. Avoid a second copy of
production pointer or cleanup logic in a proof.

## Processes

| Reproduce | What must hold | What to verify separately |
| --- | --- | --- |
| The first stage fails and the last succeeds. Retain both the failure and its stderr. | `proof_pipeline_waits_for_every_stage` tries 1–8 stages. Success requires every owned stage reaped, all successful and the pipes drained. On failure the reported index must be the rightmost failed stage. | Capture each stage’s diagnostic, preserve launch order, and handle an early consumer exit. |
| An upstream `sleep` outlives a short timeout after the last program exits. | The same check covers waiting versus initiating timeout while a stage or pipe is still outstanding. | Test real timeouts, closing pipes and reaping once on launch failure and cancellation. Keep the first cause once cleanup starts. |
| Setting a key then removing it leaves the value set. | `proof_last_environment_edit_wins` tries four edits and an arbitrary inherited value for one key. | Exercise `clearEnv`, several keys and empty values in a real child. |
| A one-line command contains `;`, `&&`, `\|\|` or `$(...)`. | `proof_one_command_gate` checks eleven operator forms in three quote states after a two-byte character. It also checks all possible individual bytes between single quotes. | The gate only validates these patterns. Test a complete lexer, empty arguments, round trips, mock launch count, literal argument identity and the absence of implicit shell retries. |

See the [runnable argument example](../examples/command_pipeline.finch).
[Runtime proofs](../crates/finch-rt/src/kani_proofs/batteries_sys.rs) check
wire validation, the capture budget and the working-directory action
passed to `posix_spawn`. [Native process tests](../crates/finch-rt/src/batteries_sys/process_rt/tests.rs)
exercise early exits, timeouts, pipe pressure and partial launches. The
[compiler tests](../crates/finchc/tests/ergo_compiler_e2e.rs) start a real
Finch executable with default signal handling and check that cancellation
of a waiting call skips the next source statement. A local command timeout
still returns a process error.

`proof_batt_sys_process_wire_and_validation` checks the actual host
information encoder with every 32-bit process ID and a path containing
`π`. The decoder needs the path length in UTF-8 bytes. Counting characters
would leave a byte unread.

## Paths

The [archiver](rfcs/closed/paths.md#what-went-wrong-in-the-archiver) must
preserve a dotted directory when replacing a file extension.
`proof_extension_keeps_directories` compares forward and backward
scans of eight arbitrary bytes. Add native tests for multiple leading
dots, an empty final component, Unicode and a trailing dot.

A variadic call is a different problem. Compare the [array and variadic
forms](rfcs/closed/paths.md#implementation-and-acceptance) using `finchc dump-mir`.
Check that the caller packs trailing arguments into one array and the
callee reads that array. Run zero, one and several arguments, including
owned strings. The [label matcher](../crates/finch-sema/src/kani_proofs.rs)
operates before lowering. The production harness
`proof_match_call_labels_variadic_tail_accepts_zero_one_many` passed
377 checks in a targeted run. Native tests still have to check the
number and ownership of arguments passed to the generated function.

## Files and directories

- **Preserve a file when source and destination alias.** The
  [original copy](rfcs/closed/files-and-directories.md#a-copy-must-never-empty-its-source)
  could empty the file. `proof_copy_plan_preserves_source` models the
  decision using device and inode pairs from already open handles.
  It assumes that opening the destination did not truncate it. Test
  that assumption with the same name, a hard link and a symlink to
  the source in a disposable directory. Verify the bytes on disk.
- **Keep a watch open.** The [gap between polls](rfcs/closed/standard-library-gaps.md#keep-a-watch-open-between-reads)
  can hide a write. `proof_watch_between_polls` considers eight events,
  a two-entry queue and a sticky rescan flag. Exercise kernel registration,
  coalescing, cancellation and descriptor cleanup separately.
  The [runtime proofs](../crates/finch-rt/src/kani_proofs/batteries_sys.rs)
  check snapshot differences, wire values and loss handling. A full
  batch that loses information becomes one `.rescan` event.
- **Check delivery and ownership separately.** A [watch loop](../stdlib/watch/watch.finch)
  once crashed when its scope released a batch twice. The compiler must
  preserve the payload while the loop uses it and release it on every
  exit. Keep testing early exits as well as changes between reads.
- **Use a real filesystem and `MemFs`.** Verify relative and absolute
  roots produce the same relative glob matches. Check the exact names.
  Empty results on both backends would hide the bug. Existing
  [file proofs](../crates/finch-rt/src/kani_proofs/ffi_and_io.rs)
  cover path bytes, offsets and handle lifecycle.

## Language and library regressions

| Feature | Native regression | Bounded checks |
| --- | --- | --- |
| [Actors and ownership](rfcs/closed/actors-and-sharing.md#evidence-and-acceptance-tests) | Reject a second alias read after `move`, including through a forwarding helper. Run the one-seat race. Drop a result without joining it. | `proof_forwarded_moves` models aliases. `proof_actor_static_site_and_mailbox` and `proof_par_result_ownership` exercise runtime state and disposal. |
| [Noncopyable handles](rfcs/closed/noncopyable-types.md#checking-the-proposal) | Reject copying a mutex or atomic through a value type. A reference to a shared owner remains usable. | `proof_copy_requirements` models propagation through eight fields. |
| [Iteration](rfcs/closed/cursors.md) and [ranges](rfcs/closed/ranges.md) | Resume a saved iterator after `break` and `return`. Check generic traversal, cancellation and cleanup. | `proof_resume_after_take` models which elements are consumed. |
| [Formatting](rfcs/closed/f-strings.md) | Check the full unsigned value of `UInt64.max`, floating-point precision, quoting and nested debug output. | Compare the decimal model with the [production formatting harnesses](../crates/finch-rt/src/kani_proofs/formatting.rs). |
| [CSV and archives](rfcs/closed/standard-library-gaps.md#work-with-files-and-records) | Split records across chunks. Verify failed extraction leaves the destination untouched. | Check byte transfer bounds and staging separately from the format tests. |

The [reference storage proof](../crates/finch-sema/src/kani_proofs.rs)
runs the same [classification](../crates/finch-sema/src/isolation.rs) as
the compiler. It varies two fields independently, including whether each
is mutable, weak or shareable. An actor stops the walk at its handle.
A class with a mutable field or a cursor cannot be shared. Only a class
with fixed fields that is not a cursor needs to inspect its payloads.
The proof supplies the payload facts. Native tests exercise the compiler
that derives them, including through nested classes.

The [ARC harnesses](../crates/finch-rt/src/kani_proofs/arc.rs) check an
empty destruction queue, last-in-first-out removal and exact allocation,
free and finalizer counts. Kani 0.68 had modeled a fresh vector's zero
capacity using the address of a mutable allocation counter. One allocation
made that vector appear to own storage. Grouping the counters in a
[single record](../crates/finch-rt/src/arc/header.rs) separated the two
objects in the model. Both proofs retain their pointer and allocation
checks. Real actor tests also exercise queue admission, cancellation,
group reclamation and a diagnostic trap in a subprocess for cyclic waits.

The [iteration lowering](../crates/finch-mir/src/lower_hir/iteration.rs)
must visit three entries for each three-item set and dictionary, five
UTF-8 bytes and two scalars for `"a😎"`. Tests that save an iterator
and advance it through an alias exercise ownership as well as the count.

The [scheduler proofs](../crates/finch-rt/src/kani_proofs/sched.rs)
verify the AArch64 instruction model and the AMD64 register layout and
initial stack. The x86-64 register tests execute a real switch, restore
both floating-point control words and check the return from a separate
native callback stack. The layout proof alone cannot validate assembly.

## Runtime builtins

The [input adapter](../crates/finch-rt/src/batteries/input.rs) converts
C argument lists into ordinary Rust inputs. The
[shared reader](../crates/finch-rt/src/ffi/buffer.rs) ties each view
to the local argument slot. A null handle means empty input. A live
string supplies validated UTF-8. Byte arrays are checked when read as
text. A non-byte array cannot be treated as storage for a byte slice.

The caller still has to supply **live, immutable buffers for the duration
of the call**. A type tag cannot validate a dangling pointer. The adapter
neither transfers ownership nor grants mutable access. A handler that
keeps data after it returns must make an owned copy. Keep operations
such as an in-place wipe behind their own exclusive-access checks.

| Executed Rust harness | Scope |
| --- | --- |
| [`proof_battery_input_adapter`](../crates/finch-rt/src/kani_proofs/batteries_crypto_regex.rs) | Uses the real macro with two aliases, an arbitrary byte and `i64`, a string containing `é` and a null input. Checks parameter order and that both buffers remain uniquely owned on return. |
| [`proof_batteries_wire_read_and_alloc_u8_array`](../crates/finch-rt/src/kani_proofs/batteries_crypto_regex.rs) | Checks borrowed bytes, text, null, element width and the production byte-copy kernel. Uses a raw allocator to avoid process-wide hook initialization. |
| [`proof_string_from_utf8_array_slice_kernel`](../crates/finch-rt/src/kani_proofs/collections.rs) | Compares the shared text reader with Rust’s UTF-8 result on every length from zero through three and all input bytes. Miri also exercises a four-byte scalar, NUL and a truncated sequence. |
| [`proof_finch_io_string_and_error_encoding`](../crates/finch-rt/src/kani_proofs/ffi_and_io.rs) | Checks string copies and ownership after releasing the source. |
| [Codec lifecycle and slot checks](../crates/finch-rt/src/kani_proofs/codec_and_core_io.rs) | Check absent result slots and handle ownership. Three harnesses replace the string allocator with an assertion that fails if it is called. This isolates the no-output paths. Test real allocated output separately. |
| [Typed output slots](../crates/finch-rt/src/kani_proofs/batteries_crypto_regex.rs) | `proof_battery_output_adapter` checks the actual macro with absent and present slots, initialization and the success and failure paths. |
| [Big-number validation](../crates/finch-rt/src/kani_proofs/batteries_crypto_regex.rs) | Checks argument guards. [Native tests](../crates/finch-rt/tests/wave2_tls_bignum_mem_test.rs) compare the [20 direct operations](rfcs/closed/runtime-builtins.md#retire-both-big-number-switches) against small-integer oracles and round-trip large magnitudes in every base. |

Run the repository checks from the root. The full script requires Miri
and Kani. Use `--native-miri` to run just the native and Miri stages.
Read the [proof review guide](verification-report.md#how-to-read-a-kani-result)
before interpreting the solver results.

```sh
cargo test -p finch-rt --test unsafe_kani_coverage
cargo test -p finch-sema --features kani-check --lib
./scripts/verify-unsafe.sh
```

For a shorter check of the relevant subset, select the same harnesses
directly.

```sh
cargo kani -p finch-rt --no-default-features -Z stubbing \
  --harness proof_stream_cursor_lifecycle \
  --harness proof_mutex_committed_grant_mutual_exclusion_and_once_unlock
cargo kani -p finch-sema --harness proof_type_facts_send_reference_requires_isolation_or_immutable_storage \
  --harness proof_type_facts_weak_edges_excluded_from_strong_cycles \
  --harness proof_int_kind_width_signedness_bounds_invariants
```

Use the unwind bounds on the [harnesses](../crates/finch-sema/src/kani_proofs.rs)
to check variadic labels and the rules for storing mutexes and atomics.

```sh
cargo kani -p finch-sema --harness proof_copy_requirements \
  --harness proof_match_call_labels_variadic_tail_accepts_zero_one_many
```

## Numbers, text and networking

| Proposal | Executable check | Still required in Finch |
| --- | --- | --- |
| [Floor division](rfcs/closed/floor-division.md) | `proof_floor_pair` tries every signed 8-bit pair. `proof_euclidean_remainder_extremes` tries every signed 64-bit dividend with divisors `-1` and `Int.min`. | Keep quotient overflow distinct from a representable remainder. Exercise both current traps and negative dates. Check the direct `-128` diagnostic separately. |
| [Modular and saturating math](rfcs/closed/floor-division.md) | `proof_add_residues` uses a wider oracle on reduced 64-bit operands. `proof_signed_saturation` compares six signed 8-bit operations with explicit clamping. | Check reduction of negative operands, multiplication, exponentiation, every width and zero policy. Keep native large-product fixtures. |
| [Random](rfcs/closed/random.md) | `proof_uniform_offset` checks the accepted interval for every nonzero 8-bit width. `proof_random_signed_bounds` checks the sign-bit transform for 64-bit intervals. | Test published generator vectors and scripted retries, including width one and a range crossing zero. A uniform input assumption says nothing about entropy quality. |
| [Endian operations](rfcs/closed/endianness.md) | `proof_endian_offset_and_bytes` checks signed offsets, shifts and both byte orders for 1, 2, 4 and 8 bytes against Rust’s byte arrays. | Check signed decoding, untouched prefix and suffix, no partial write and no cursor advance on a short input. |
| [String and array search](rfcs/closed/string-and-array-search.md) | `proof_byte_search_bounds` checks first and last byte matches in every valid subrange of an eight-byte input. | Exercise repeated substrings, overlapping matches, graphemes, absent delimiters and callback order. Test [conversions](rfcs/closed/string-conversions.md) independently of JSON. |
| [IP and DNS](rfcs/closed/ip-and-dns.md) | [Production proofs](../crates/finch-rt/src/kani_proofs/network.rs) cover IP masks, native sockaddr copies and the dispatch-versus-cancel transition. [Integer read proofs](../crates/finch-rt/src/kani_proofs/batteries_crypto_regex.rs) check the 2-, 4- and 8-byte native reads used by `endian`. [Finch tests](../stdlib/dns/wire_tests.finch) check DNS name compression and record bounds. `proof_resolver_admission_handoff` checks two FIFO waiters, cancellation before and after a grant, and delivery of at most one wake per registration. The design model below explores longer event sequences. | Reject malformed bracketed addresses, exercise a saturated pool, late replies, shutdown and protocol bounds with local fixtures. Eventual return from the OS remains an assumption. |
| [Terminal styling](rfcs/closed/terminal-styling.md) and [test-only imports](rfcs/closed/test-only-imports.md) | Use exact output bytes and module-graph assertions. | Verify style reset and plain output, then verify the `Duration` JSON test runs without adding a normal dependency for consumers. |

## Run the design checks

Extract only the Rust blocks from this file into a temporary directory.
The extraction keeps each check beside the discussion and leaves the
compiler, runtime and public libraries unchanged. Kani can select one
check by appending `--harness proof_one_command_gate`.

```sh
work=$(mktemp -d)
awk '/^```rust$/ { emit = 1; next } /^```$/ { emit = 0 } emit' \
    docs/kani-regressions.md > "$work/finch_rfc_contracts.rs"
(cd "$work" && kani finch_rfc_contracts.rs --output-format terse)
```

Open a group to inspect the exact bounds. A failed assertion or unwind
check needs investigation. A timeout is inconclusive.

<details>
<summary>Command syntax, pipelines and the environment</summary>

```rust
// Validate syntax before launching a process. This gate does not split words.
fn gate(line: &[u8]) -> Result<(), usize> {
    let mut quote = 0;
    let mut slash = false;
    let mut i = 0;
    while i < line.len() {
        let c = line[i];
        if matches!(c, 0 | b'\r' | b'\n') {
            return Err(i);
        }
        if slash {
            slash = false;
        } else if quote == b'\'' {
            if c == quote {
                quote = 0;
            }
        } else if c == b'\\' {
            slash = true;
        } else if c == b'`' || (c == b'$' && line.get(i + 1) == Some(&b'(')) {
            return Err(i);
        } else if quote == b'"' {
            if c == quote {
                quote = 0;
            }
        } else if c == b'\'' || c == b'"' {
            quote = c;
        } else if matches!(c, b';' | b'&' | b'|' | b'<' | b'>' | b'(' | b')') {
            return Err(i);
        }
        i += 1;
    }
    if quote != 0 || slash { Err(i) } else { Ok(()) }
}

#[kani::proof]
#[kani::unwind(12)]
fn proof_one_command_gate() {
    let op: &[u8] = match kani::any::<u8>() % 11 {
        0 => b";",
        1 => b"&&",
        2 => b"||",
        3 => b"$(x)",
        4 => b"`x`",
        5 => b"|",
        6 => b">",
        7 => b"(",
        8 => b")",
        9 => b"<",
        _ => b"&",
    };
    let mut line = *b"t \xc3\xa9      ";
    let q = match kani::any::<u8>() % 3 {
        0 => 0,
        1 => b'\'',
        _ => b'"',
    };
    let start = if q == 0 {
        4
    } else {
        line[4] = q;
        5
    };
    for i in 0..op.len() {
        line[start + i] = op[i];
    }
    if q != 0 {
        line[start + op.len()] = q;
    }
    let result = gate(&line);
    let substitution = op[0] == b'$' || op[0] == b'`';
    if q == 0 || (q == b'"' && substitution) {
        assert_eq!(result, Err(start));
    } else {
        assert!(result.is_ok());
    }
    kani::cover!(q == b'"' && op[0] == b'$' && result == Err(5));
    kani::cover!(q == b'\'' && op[0] == b';' && result.is_ok());
    let b: u8 = kani::any();
    assert_eq!(gate(&[b'\'', b, b'\'']).is_ok(), !matches!(b, 0 | b'\n' | b'\r' | b'\''));
    assert!(gate(b"t \\;").is_ok());
    assert!(gate(b"t \\\n").is_err());
}

// Bit i names stage i. Track every child until the whole job is reaped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Job {
    Wait,
    Timeout,
    Failed(u8),
    Done,
}

fn decision(owned: u8, reaped: u8, failed: u8, open: bool, expired: bool) -> Job {
    if owned & !reaped != 0 || open {
        return if expired { Job::Timeout } else { Job::Wait };
    }
    let bad = failed & owned;
    if bad == 0 { Job::Done } else { Job::Failed(7 - bad.leading_zeros() as u8) }
}

#[kani::proof]
fn proof_pipeline_waits_for_every_stage() {
    let n = 1 + kani::any::<u8>() % 8;
    let owned = ((1u16 << n) - 1) as u8;
    let reaped: u8 = kani::any();
    let failed: u8 = kani::any();
    let pipes: bool = kani::any();
    let expired: bool = kani::any();
    let out = decision(owned, reaped, failed, pipes, expired);
    let i = kani::any::<u8>() % n;
    let bit = 1u8 << i;
    let finished = reaped & owned == owned && !pipes;
    if reaped & bit == 0 || pipes {
        assert!(out == if expired { Job::Timeout } else { Job::Wait });
    }
    if finished && failed & bit != 0 {
        assert!(matches!(out, Job::Failed(index) if index >= i));
    }
    match out {
        Job::Done => assert!(finished && failed & bit == 0),
        Job::Failed(index) => {
            assert!(finished && index < n && failed & (1 << index) != 0);
            if i > index {
                assert_eq!(failed & bit, 0);
            }
        }
        Job::Wait | Job::Timeout => assert!(!finished),
    }
    kani::cover!(n == 2 && reaped == 3 && failed == 1 && out == Job::Failed(0));
    kani::cover!(n == 2 && reaped == 2 && out == Job::Timeout);
    kani::cover!(n == 4 && failed == 5 && out == Job::Failed(2));
    kani::cover!(out == Job::Done);
}

// Four edits to one key. None is removal, Some(0) is an ordinary value.
#[kani::proof]
#[kani::unwind(6)]
fn proof_last_environment_edit_wins() {
    let edits: [Option<u8>; 4] = kani::any();
    let mut set = None;
    let mut remove = false;
    for edit in edits {
        match edit {
            Some(value) => {
                remove = false;
                set = Some(value);
            }
            None => {
                remove = true;
                set = None;
            }
        }
    }
    assert_ne!(remove, set.is_some());
    let mut child: Option<u8> = kani::any();
    if remove {
        child = None;
    }
    if set.is_some() {
        child = set;
    }
    assert_eq!(child, edits[3]);
    kani::cover!(edits[2].is_some() && child.is_none());
    kani::cover!(edits[2].is_none() && child == Some(0));
}
```

</details>

<details>
<summary>Paths, file identity and asynchronous events</summary>

```rust
// Path bytes. Emit a cut immediately before the final extension.
fn extension_cut(p: &[u8; 8]) -> usize {
    let mut after_name_byte = false;
    let mut cut = p.len();
    for (i, &b) in p.iter().enumerate() {
        match b {
            b'/' => {
                after_name_byte = false;
                cut = p.len();
            }
            b'.' if after_name_byte => cut = i,
            b'.' => {}
            _ => after_name_byte = true,
        }
    }
    cut
}

#[kani::proof]
#[kani::unwind(10)]
fn proof_extension_keeps_directories() {
    let p: [u8; 8] = kani::any();
    let cut = extension_cut(&p);
    // Independent specification. Search backwards within the last name.
    let mut i = p.len();
    let mut last = p.len();
    let mut eligible = false;
    while i > 0 {
        i -= 1;
        if p[i] == b'/' {
            break;
        }
        if p[i] == b'.' {
            if last == p.len() {
                last = i;
            }
        } else if last < p.len() {
            eligible = true;
        }
    }
    assert_eq!(cut, if eligible { last } else { p.len() });
    kani::cover!(cut < 8 && p[1] == b'.' && p[2] == b'/');
}

// The destination is opened without truncating. It may be missing,
// non-regular, or an alias of the source through a different pathname.
fn may_truncate(src: (u64, u64), dst: Option<(u64, u64)>, regular: bool) -> bool {
    let Some((device, inode)) = dst else {
        return false;
    };
    regular && (device != src.0 || inode != src.1)
}

#[kani::proof]
fn proof_copy_plan_preserves_source() {
    let src: (u64, u64) = kani::any();
    let dst: Option<(u64, u64)> = kani::any();
    let regular: bool = kani::any();
    let truncate = may_truncate(src, dst, regular);
    if dst == Some(src) || dst.is_none() || !regular {
        assert!(!truncate);
    } else {
        assert!(truncate);
    }
    kani::cover!(regular && dst == Some(src));
    kani::cover!(truncate && matches!(dst, Some(id) if id.1 == src.1));
}

// One persistent subscription with a two-event queue. Any dropped
// information must remain visible as a rescan, even after later writes.
#[kani::proof]
#[kani::unwind(9)]
fn proof_watch_between_polls() {
    let reads: u8 = kani::any();
    let overflow: u8 = kani::any();
    let mut queued = 0u8;
    let mut rescan = false;
    let mut writes = 0u8;
    let mut lost = false;
    for i in 0..8 {
        if reads & (1 << i) != 0 {
            assert_eq!(rescan, lost || writes > 2);
            if !rescan {
                assert_eq!(writes, queued);
            }
            kani::cover!(i == 2 && writes == 1 && queued == 1 && !rescan);
            kani::cover!(rescan && writes == 3);
            queued = 0;
            rescan = false;
            writes = 0;
            lost = false;
        } else if overflow & (1 << i) != 0 {
            rescan = true;
            lost = true;
        } else {
            writes += 1;
            if queued == 2 {
                rescan = true;
            } else {
                queued += 1;
            }
        }
    }
}

// All orderings of claiming a queued lookup, cancelling and completing.
// The worker owns a running request until the system resolver returns.
#[kani::proof]
#[kani::unwind(7)]
fn proof_resolver_once() {
    let events: [u8; 5] = kani::any();
    let (mut queued, mut busy, mut waiting) = (true, false, true);
    let (mut delivered, mut released) = (0u8, 0u8);
    let mut cancelled_first = false;
    for e in events {
        match e % 3 {
            0 if queued => {
                queued = false;
                busy = true;
            }
            1 if waiting => {
                cancelled_first = true;
                waiting = false;
                if queued {
                    queued = false;
                    released += 1;
                }
            }
            2 if busy => {
                busy = false;
                released += 1;
                if waiting {
                    waiting = false;
                    delivered += 1;
                }
            }
            _ => {}
        }
        assert_eq!(u8::from(queued) + u8::from(busy) + released, 1);
        assert!(delivered <= released);
        if cancelled_first {
            assert_eq!(delivered, 0);
        }
        if released == 1 {
            assert!(!waiting);
        }
        kani::cover!(busy && cancelled_first);
        kani::cover!(delivered == 1);
    }
    // A cancelled blocking call can still have an outstanding owner.
    if busy {
        assert_eq!(released, 0);
    }
}
```

</details>

<details>
<summary>Ownership, value copies, iteration and formatting</summary>

```rust
// Each argument bit denotes a required handoff. Each row of aliases
// says which of eight caller bindings would be consumed by that argument.
#[kani::proof]
#[kani::unwind(10)]
fn proof_forwarded_moves() {
    let left: u8 = kani::any();
    let right: u8 = kani::any();
    let declared: u8 = kani::any();
    let aliases: [u8; 8] = kani::any();
    let inferred = left | right;
    let allowed = inferred == declared;
    let mut usable = u8::MAX;
    for i in 0..8 {
        if declared & (1 << i) != 0 {
            usable &= !aliases[i];
        }
    }
    let i = (kani::any::<u8>() % 8) as usize;
    let actual = if kani::any() { left } else { right };
    if actual & (1 << i) != 0 {
        if allowed {
            assert_eq!(usable & aliases[i], 0);
        }
        if declared & (1 << i) == 0 {
            assert!(!allowed);
        }
    }
    kani::cover!(left == 1 && right == 0 && declared == 0 && !allowed);
    kani::cover!(allowed && aliases[0] == 3 && declared == 1 && usable == 252);
}

// A nested value may contain several distinct resources. A reference
// to the owning class does not copy any of its fields.
#[kani::proof]
fn proof_copy_requirements() {
    let mutexes: u8 = kani::any();
    let atomics: u8 = kani::any();
    let references: u8 = kani::any();
    let nested = (mutexes | atomics) & !references;
    let other: u8 = kani::any();
    let may_copy = (nested | other) == 0;
    let i = 1u8 << (kani::any::<u8>() % 8);
    if references & i == 0 && (mutexes & i != 0 || atomics & i != 0) {
        assert!(!may_copy);
    }
    if references == u8::MAX && other == 0 {
        assert!(may_copy);
    }
    kani::cover!(may_copy && mutexes != 0);
    kani::cover!(!may_copy && atomics != 0 && mutexes == 0);
}

// filter(...).take(k) over one existing iterator, with an early exit
// after stop accepted items. Each bit is the predicate at one position.
#[kani::proof]
#[kani::unwind(10)]
fn proof_resume_after_take() {
    let matches: u8 = kani::any();
    let k = kani::any::<u8>() % 9;
    let stop = kani::any::<u8>() % 9;
    let mut pos = 0;
    let mut got = 0;
    for _ in 0..k {
        if got == stop {
            break;
        }
        while pos < 8 && matches & (1 << pos) == 0 {
            pos += 1;
        }
        if pos == 8 {
            break;
        }
        pos += 1;
        got += 1;
    }
    let required = k.min(stop);
    let seen = ((1u16 << pos) - 1) as u8;
    assert_eq!((matches & seen).count_ones(), u32::from(got));
    assert_eq!(u32::from(got), matches.count_ones().min(u32::from(required)));
    if got < required {
        assert_eq!(pos, 8);
    }
    if required == 0 {
        assert_eq!(pos, 0);
    }
    if got > 0 && got == required {
        assert_ne!(matches & (1 << (pos - 1)), 0);
    }
    kani::cover!(k == 4 && stop == 1 && matches == 0b1010 && pos == 2);
}

// Decimal digits are extracted as unsigned values. Check the whole u8
// domain and the UInt64 input that used to print as -1.
fn decimal(mut x: u64) -> ([u8; 20], usize) {
    let mut digits = [0; 20];
    let mut i = 20;
    loop {
        i -= 1;
        digits[i] = b'0' + (x % 10) as u8;
        x /= 10;
        if x == 0 {
            return (digits, i);
        }
    }
}

#[kani::proof]
#[kani::unwind(22)]
fn proof_unsigned_decimal() {
    let n: u8 = kani::any();
    let (d, first) = decimal(u64::from(n));
    assert!(first < 20 && (n == 0 || d[first] != b'0'));
    let mut recovered = 0u16;
    for i in first..20 {
        assert!(d[i] >= b'0' && d[i] <= b'9');
        recovered = recovered * 10 + u16::from(d[i] - b'0');
    }
    assert_eq!(recovered, u16::from(n));
    assert_eq!(decimal(u64::MAX), (*b"18446744073709551615", 0));
    kani::cover!(n == 255 && first == 17);
}
```

</details>

<details>
<summary>Byte order, searches and numeric bounds</summary>

```rust
#[kani::proof]
#[kani::unwind(10)]
fn proof_endian_offset_and_bytes() {
    let n: i64 = kani::any();
    let at: i64 = kani::any();
    let width = 1_i64 << (kani::any::<u8>() % 4);
    let fits = at >= 0 && n >= width && at <= n - width;
    let end = i128::from(at) + i128::from(width);
    assert_eq!(fits, at >= 0 && end <= i128::from(n));
    if fits {
        assert!(at + width <= n);
    }
    let big: bool = kani::any();
    let x: u64 = kani::any();
    let mut bytes = [0u8; 8];
    let w = width as usize;
    for i in 0..w {
        let shift = if big { 8 * (w - 1 - i) } else { 8 * i };
        bytes[i] = (x >> shift) as u8;
        let expected = if big { x.to_be_bytes()[8 - w + i] } else { x.to_le_bytes()[i] };
        assert_eq!(bytes[i], expected);
    }
    let mut value = 0_u64;
    for i in 0..w {
        value = (value << 8) | u64::from(bytes[if big { i } else { w - 1 - i }]);
    }
    assert_eq!(value, x & (u64::MAX >> (64 - 8 * w)));
    kani::cover!(at == i64::MAX && n == i64::MAX && !fits);
    kani::cover!(width == 8 && at == 1 && fits && big);
}

#[kani::proof]
#[kani::unwind(10)]
fn proof_byte_search_bounds() {
    let haystack: [u8; 8] = kani::any();
    let key: u8 = kani::any();
    let a = kani::any::<u8>() % 9;
    let b = kani::any::<u8>() % 9;
    let lo = a.min(b) as usize;
    let hi = a.max(b) as usize;
    let mut first = hi;
    let mut last = hi;
    for i in lo..hi {
        if haystack[i] == key {
            if first == hi {
                first = i;
            }
            last = i;
        }
    }
    if first != hi {
        assert!(lo <= first && first <= last && last < hi);
        assert!(haystack[first] == key && haystack[last] == key);
    } else {
        assert_eq!(last, hi);
    }
    let i = (kani::any::<u8>() % 8) as usize;
    if lo <= i && i < hi && haystack[i] == key {
        assert!(first <= i && i <= last);
    }
    kani::cover!(lo == 1 && hi == 5 && first == 1 && last == 4);
}

// A signed floor quotient and remainder. Exhaust all pairs of i8 inputs.
fn split_floor(a: i8, b: i8) -> Option<(i8, i8)> {
    let q = a.checked_div(b)?;
    let r = a % b;
    if r != 0 && (r < 0) != (b < 0) { Some((q - 1, r + b)) } else { Some((q, r)) }
}

#[kani::proof]
fn proof_floor_pair() {
    let a: i8 = kani::any();
    let b: i8 = kani::any();
    let result = split_floor(a, b);
    assert_eq!(result.is_none(), b == 0 || (a == i8::MIN && b == -1));
    if let Some((q, r)) = result {
        assert_eq!(i16::from(q) * i16::from(b) + i16::from(r), i16::from(a));
        assert!(r == 0 || (r < 0) == (b < 0));
        assert!(i16::from(r).abs() < i16::from(b).abs());
    }
    kani::cover!(a > 0 && b < 0 && result == Some((-3, -2)));
}

#[kani::proof]
fn proof_euclidean_remainder_extremes() {
    let a: i64 = kani::any();
    let b = if kani::any() { i64::MIN } else { -1 };
    let r = if b == -1 { 0 } else { a % b };
    let fixed = if r < 0 { r - b } else { r };
    let expected = if b == -1 || a == i64::MIN {
        0
    } else if a < 0 {
        i128::from(a) + (1_i128 << 63)
    } else {
        i128::from(a)
    };
    assert_eq!(i128::from(fixed), expected);
    kani::cover!(a == i64::MIN && b == -1);
    kani::cover!(a == -1 && fixed == i64::MAX);
}

// Each operand is already reduced. No addition is allowed to overflow.
#[kani::proof]
fn proof_add_residues() {
    let m: i64 = kani::any();
    let a: i64 = kani::any();
    let b: i64 = kani::any();
    if a < 0 || b < 0 || a >= m || b >= m {
        return;
    }
    let gap = m - b;
    let r = if a >= gap { a - gap } else { a + b };
    let sum = i128::from(a) + i128::from(b);
    assert!(r >= 0 && r < m);
    assert!(sum == i128::from(r) || sum == i128::from(r) + i128::from(m));
    kani::cover!(m == i64::MAX && sum > i128::from(i64::MAX));
}

#[kani::proof]
fn proof_signed_saturation() {
    let a: i8 = kani::any();
    let b: i8 = kani::any();
    let clamp = |x: i16| x.clamp(-128, 127) as i8;
    let x = i16::from(a);
    let y = i16::from(b);
    assert_eq!(a.saturating_add(b), clamp(x + y));
    assert_eq!(a.saturating_sub(b), clamp(x - y));
    assert_eq!(a.saturating_mul(b), clamp(x * y));
    assert_eq!(a.saturating_neg(), clamp(-x));
    assert_eq!(a.saturating_abs(), clamp(x.abs()));
    if b != 0 {
        assert_eq!(a.saturating_div(b), clamp(x / y));
    }
    kani::cover!(a == i8::MIN && b == -1);
}

// Bias after rejection. An interval of accepted words has a whole
// number of complete residue cycles. No assumptions about the generator.
#[kani::proof]
fn proof_uniform_offset() {
    let width: u8 = kani::any();
    if width == 0 {
        return;
    }
    let threshold = 0_u8.wrapping_sub(width) % width;
    let accepted = 256_u16 - u16::from(threshold);
    assert!(accepted >= u16::from(width));
    assert_eq!(accepted % u16::from(width), 0);
    let x: u8 = kani::any();
    if x >= threshold {
        assert!(x % width < width);
    }
    kani::cover!(x < threshold);
    kani::cover!(width == u8::MAX && x >= threshold);
}

#[kani::proof]
fn proof_random_signed_bounds() {
    let lo: i64 = kani::any();
    let hi: i64 = kani::any();
    if lo >= hi {
        return;
    }
    let key = |x: i64| (x as u64) ^ (1_u64 << 63);
    let span = key(hi) - key(lo);
    assert!(span > 0);
    let offset: u64 = kani::any();
    if offset < span {
        let out = ((key(lo) + offset) ^ (1_u64 << 63)) as i64;
        assert!(lo <= out && out < hi);
        assert_eq!(i128::from(out) - i128::from(lo), i128::from(offset));
        kani::cover!(lo == i64::MIN && hi == 1 && out == 0);
    }
}
```

</details>
