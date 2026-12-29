# Stress testing Finch

Each program here is a small application with an answer it can check. Run the
ordinary suite from the workspace root. The test runner asks Cargo to build
the matching runtime. You'll need a native linker, an executable temporary
directory and permission to bind a loopback socket. If your system mounts
`/tmp` with `noexec`, set `TMPDIR` to a directory that permits execution.
On Linux, check the [library and kernel requirements](../guide/src/getting-started.md#building-a-native-program-for-linux)
including support for `io_uring`.

```sh
cargo test --locked -p finchc --test stress -- --nocapture
cargo test --locked -p finchc --test actor_cancel_cycles
```

The [runner](../crates/finchc/tests/stress.rs) reads all 32 stand-alone
`.finch` programs once at startup. A generated program also exercises large
call graphs and long chains of optional calls. The runner disables the build
cache, compiles each input with and without Finch optimizations and launches
each executable in a fresh process.
A run must succeed, print one line beginning with `ok <file stem> ` and give
the same answer in both builds. The programs use `precondition` so checks
survive optimization. A timeout catches hangs. Timing does not decide whether
a program passes. Compilation has a 120-second limit per build. Each normal
run and leak scan has 30 seconds. Each heavy run has 120 seconds.

## Standard library reference checks

Start with the [module test index](stdlib/reference/README.md) to find
the cases and three upstream projects behind each module. Run
`cargo test --locked -p finchc --test stdlib_native_exec` to verify
coverage and run the cases as native programs.

The [Finch program](stdlib/check.finch) and [Python runner](../scripts/test-stdlib.py)
calculate the same results independently. Every native CI runner compiles
the program twice and checks both executables against the same inputs.
This catches a wrong result even when both Finch builds agree.

```sh
cargo build --release --locked -p finchc -p finch-rt
python3 -I scripts/test-stdlib.py
python3 -I scripts/test-stdlib.py --suite steps --seed second --samples 4096
python3 -I scripts/test-timezones.py
python3 -I scripts/test-archives.py
python3 -I scripts/test-forms.py
python3 -I scripts/test-conformance.py
```

Use Python 3.9 or later. No packages or network access are required.
`--samples 0` runs just the fixed cases. A failing comparison prints
the profile, the input argument and both results. Rerun the same suite
with the same seed and sample count. To inspect a single argument, run
`finchc run stress/stdlib/check.finch -- 'step,-7,6,3'`. The driver reads values
from its argument list. Shell text, paths and URLs are data only.

The [time-zone check](../scripts/test-timezones.py) reads the same system
files as [Finch](stdlib/zones.finch) with Python's `zoneinfo`. It checks
both sides of each recorded transition in 12 zones and samples dates
outside the recorded range. It also tests local times inside skipped and
repeated intervals, including the first and last second. Use `--all`
to include every zone available to both runtimes. To replay one case,
run `finchc run stress/stdlib/zones.finch -- America/New_York 2026-03-08T02:30:00`.
Supply epoch seconds instead of a local timestamp to check the reverse
conversion.

The [offline conformance suites](stdlib/conformance/README.md) run
JSONTestSuite, TOML 1.0, regex, Unicode grapheme breaks and Unicode normalization
in both profiles on each host. The runner checks every input against
its upstream expectation or an explicit Finch rule. Use
`python3 -I scripts/test-conformance.py --suite json` to rerun one suite.

These suites adapt testing ideas with original Finch programs and inputs.

| Suite | What to check | Inspiration |
| --- | --- | --- |
| `dates` | Epoch days, calendar dates and ISO week years across New Year and leap centuries | [CPython datetime](https://github.com/python/cpython/blob/3.14/Lib/test/datetimetester.py) |
| `addresses` | Network bytes at every prefix length, address classes and canonical round trips | [Go netip](https://go.dev/src/net/netip/netip_test.go) |
| `arithmetic` | Signed division, the representable remainder of `Int.min / -1` and saturation against unbounded integers | Python integer arithmetic |
| `encodings` | Binary input, UTF-8 validity, hex, Base32, Base64, URL-safe padding and percent escapes | [Go base64](https://go.dev/src/encoding/base64/base64_test.go) |
| `words` and `floats` | Unaligned loads, exact binary32 and binary64 bits, rounding, overflow and signed zero | [CPython floats](https://github.com/python/cpython/blob/3.14/Lib/test/test_float.py) and Python `struct` |
| `packets` | Compare field values and repacked bytes separately. Mix zero counts, padding, fixed strings, booleans, signed and unsigned integers, and binary64. Check short and long buffers. | Python `struct` using consecutive fields, including for Finch's `@` prefix |
| `varints` | Exercise each seven-bit boundary, all invalid tenth bytes, short buffers and overlong zeros. Compare unsigned and ZigZag values, canonical bytes and cursor positions. | Python arbitrary-precision division by 128 |
| `formats` | Interpret a word as signed, unsigned and binary64. Compare zero padding, grouping, exponents, exact ties and percentages with a single rounding step. | Python `format` and `decimal.Decimal.from_float` |
| `comparisons` | All six binary64 comparisons and absolute tolerances just below and exactly at the gap, including subnormals, signed zeros, infinities and NaNs | Python comparisons and `math.isclose` with zero relative tolerance for finite pairs |
| `decimals` | Compare scaled integers, exact sums, differences, products, division and all five rounding modes on both sides of a tie | [CPython decimal tests](https://github.com/python/cpython/blob/3.14/Lib/test/test_decimal.py) and [decimal quantize](https://docs.python.org/3/library/decimal.html#decimal.Decimal.quantize) |
| `steps` | A stride larger than the remaining interval, resuming the same iterator, forward and reverse steps near both integer limits | [Rust step_by](https://github.com/rust-lang/rust/blob/master/library/coretests/tests/iter/adapters/step_by.rs) |
| `containers` | Save, modify and restore queues and stacks while advancing cursors over earlier versions. Distinguish empty from a stored `nil`. | Python lists, copies and forward and reverse iterators |
| `array_edits` | Insert, remove and replace optional elements, drop the tail, take a slice and append an array to itself while preserving a snapshot. Include both extremes of `Int`. | Python slicing and concatenation with one character per slot |
| `dictionaries` | Compare each edited key in the live dictionary and its snapshot, then compare counts and all entries after growth, removal and restoration. Distinguish absent keys from stored `nil` values. | Python dictionaries with `None` values and independent copies |
| `grouping` | Group ASCII words by length, preserving duplicates and input order. Invert the map from positions to lengths and compare every position in each bucket. | Python dictionaries of lists |
| `paths` | Normalization twice, root, trailing slash, leading dots and extension splitting | [Go path](https://go.dev/src/path/path_test.go) and [CPython POSIX paths](https://github.com/python/cpython/blob/3.14/Lib/test/test_posixpath.py) |
| `arguments` | Split independently quoted arguments, including empty words and adjoining fragments, then join and split again | [CPython shlex](https://github.com/python/cpython/blob/3.14/Lib/test/test_shlex.py) |
| `records` | Parse CSV from another writer, including quotes, embedded line breaks and empty final fields, then round-trip through Finch | [Go CSV reader](https://go.dev/src/encoding/csv/reader_test.go) and [CPython CSV](https://github.com/python/cpython/blob/3.14/Lib/test/test_csv.py) |
| `links` | Resolve relative paths without rewriting query or fragment data | [Go URL](https://go.dev/src/net/url/url_test.go) and [RFC 3986 section 5.4](https://www.rfc-editor.org/rfc/rfc3986#section-5.4) |
| `compressed` | Read gzip files with multiple members, zlib and raw deflate at each compression level. Check total output limits and truncated final members | [Python gzip](https://docs.python.org/3/library/gzip.html#gzip.decompress) and [RFC 1952](https://www.rfc-editor.org/rfc/rfc1952#section-2.2) |
| `json_text` | Decode Unicode scalars written literally and as escapes, including paired surrogate escapes, and check the Finch round trip | [CPython JSON strings](https://github.com/python/cpython/blob/3.14/Lib/test/test_json/test_unicode.py) |
| `matches` | Compare match positions in bytes, including empty matches between multibyte Unicode scalars | [Rust regex empty matches](https://github.com/rust-lang/regex/blob/master/testdata/empty.toml) and Python `re` |
| `lines` | Compare decoded lines and exact byte transcripts across CRLF, split UTF-8, decoding errors and short reads at EOF | Python `io.BytesIO` in binary mode and strict UTF-8 decoding |

Only compare behavior the libraries share. For example, Finch collapses
all repeated leading slashes in filesystem paths, preserves empty segments
in URI paths and rejects unquoted shell operators. Keep those rules and
error cases in the relevant Finch module tests. When a new input exposes
a bug, add its smallest standalone example to those tests as well.

The [HTTP redirect tests](../stdlib/http/redirect_tests.finch) use the
method tables in [Go](https://go.dev/src/net/http/client_test.go) and
the request checks in [HTTPX](https://github.com/encode/httpx/blob/master/tests/client/test_redirects.py)
as inspiration. Finch defines its own [redirect policy](../guide/src/stdlib/tls-and-http.md#how-redirects-change-a-request).
The tests check each hop, including which body headers survive a method change.

### Database drivers against real servers

`scripts/test-databases.py` runs the PostgreSQL, MySQL, Redis and SQLite
drivers against PostgreSQL 19 and 15, MySQL 8.4, MariaDB 11.8, Redis 8.12,
Valkey 9.2 and the SQLite library of this machine. It needs Docker or Podman
and the release tools. The servers are tested at the same time, which takes
three to five minutes.

```sh
cargo build --release --locked -p finch-pkg -p finchc -p finch-rt
python3 -I scripts/test-databases.py
python3 -I scripts/test-databases.py --only postgres,mysql-8.4 --filter transaction
python3 -I scripts/test-databases.py --only sqlite # needs no Docker
```

Each server is a pinned official image in a container of its own, with a
password for this run and a port on 127.0.0.1. The script removes its
containers when it ends, also after Ctrl-C, and touches no others. The images
stay for the next run. `docker rm -fv $(docker ps -aq --filter
label=finch-test-databases)` removes containers left behind by `kill -9`.

To test a server that is already running, pass its address. The checks create
and drop tables, change settings and end sessions, so use one without other
data. Checks that need test accounts, certificates or the server's own client
are reported as skipped.

```sh
python3 -I scripts/test-databases.py --server postgres=postgresql://me:pw@127.0.0.1:5432/scratch
```

The exit status is 0 if every chosen server was tested and passed, 1 after a
failure and 77 if a server was skipped, for example without Docker. A line
with `gap` describes wanted behavior that the drivers do not have yet. The
check fails once it starts to work, so that the mark is removed.

The programs are in `stress/databases/src`. `contract.finch` and `pools.finch`
hold the checks that every SQL driver must pass, and `inserted.finch` those of `insertRows`. A file for each driver covers
its types, logins, TLS and errors, and compares values with `psql`, `mysql` or
`redis-cli` in the container. After fixing a driver, also add a fast test with
the captured bytes to the module's own `*_tests.finch`.

For channel binding, `scripts/postgres_tls_proxy.py` stands between the driver and PostgreSQL and ends TLS
itself. With the certificate of the server it reads which login the server accepts. With another
one that the driver trusts, or if it hides the offer of the server, the login must fail.

### Speed of the database drivers

`stress/drivers/run.py` does the same database work with Finch, Rust and Node and
prints a table. It needs Linux, Docker, Cargo and Node, and a machine without other work.

```sh
python3 -I stress/drivers/run.py build --work /var/tmp/speed --finch target/release/finch
python3 -I stress/drivers/run.py measure --work /var/tmp/speed --server postgres --rounds 5 --steady
python3 -I stress/drivers/run.py table --work /var/tmp/speed --server postgres
```

`--steady` keeps the clocks of the cores up. Without it a machine that saves power
can charge a short call several times the CPU time and hide the differences.

### Forms with files

The [form check](../scripts/test-forms.py) writes random `multipart/form-data`
bodies and compares what [Finch](stdlib/forms.finch) and Python's `email` package
read from them. The data is full of pieces of the boundary, and it arrives in
pieces of 1 byte to 16 KiB. Every fourth form breaks off before its last boundary,
and Finch must refuse it. The check then sends a file of 1 GiB through the reader
and fails if the memory grows. Use `--speed` on a quiet machine to compare the
worst input with zeros.

### Archive interoperability

The [archive check](../scripts/test-archives.py) writes a ZIP file with
Python, [converts it to tar in Finch](stdlib/archives.finch) and reads the
tar with Python. Then it runs the opposite conversion. It checks names,
order, kinds and every byte without extracting entries to disk. Changing
formats forces Finch to read and write each entry. A bug shared by a
Finch reader and its matching writer cannot hide in a round trip.

Try an empty archive, a directory beside an empty file, names that fill
both ustar fields and data just below and above the 512-byte and 64 KiB
boundaries. The ZIP writer gets both a seekable buffer and a pipe. A pipe
forces it to place sizes and checksums after the payload. The error
cases require a diagnostic, a normal error exit and no output file.
These cases draw on the [Go tar reader tests](https://go.dev/src/archive/tar/reader_test.go)
and [CPython ZIP tests](https://github.com/python/cpython/blob/3.14/Lib/test/test_zipfile/test_core.py).

## When objects end

A call borrows an argument that the called function does not keep. That must
never move the end of an object that a program can see. The [order
check](../scripts/test-drop-order.py) writes random programs that pass objects
through functions, closures, trait objects, fields and early exits. After each
step they print which objects have ended, in which order, and which ones a weak
reference still finds. The output has to be the same with and without borrowing.
The native programs also use tasks, `par let`, `move` and cancellation.

```sh
cargo build --release --locked -p finchc -p finch-rt
python3 -I scripts/test-drop-order.py --count 300
python3 -I scripts/test-drop-order.py --native --count 40
python3 -I scripts/test-drop-order.py --first 121 --count 1 --keep /tmp/order
```

## Incomplete editor input

The [edit suite](../scripts/test-compiler.py) starts with [small, valid
programs](edits/). For each program it cuts the text at each token,
deletes or replaces one token, and copies short snippets to a different
position. Each edit goes through a fresh `finchc dump-clif` process
with a timeout. An edit must either produce a diagnostic with a file,
line and column, or reach native code generation in both normal and
optimized modes. The runner never executes edited programs.

```sh
cargo build --release --locked -p finchc
python3 -I scripts/test-compiler.py
python3 -I scripts/test-compiler.py --reference --tokens 12 --pastes 12 --timeout 60
python3 -I scripts/test-compiler.py --programs --tokens 12 --pastes 12 --timeout 60
python3 -I scripts/test-compiler.py --programs --case socket_handoff --seed finch-1-hardening --pastes 130
python3 -I scripts/test-compiler.py --case iterator --seed second --pastes 1000
python3 -I scripts/test-compiler.py --reference --case redis
```

Linux x64 CI runs the first three checks. The second samples token
positions and pastes in every standalone [standard library client](stdlib/reference/).
It leaves out the four suites that need private helpers. The third samples
[standalone examples](../examples/) and the [stress programs](./). Only
top-level `.finch` files are included so each program can compile on its own.

The remaining commands explore one program at a time. Omit `--tokens` to
edit every token. For example, an extra `}` in Redis and TOML tests exposed
a compiler crash when a [recursive value](edits/recursive.finch) moved to
module scope. Deleting the opening parenthesis in `listener.localPort()`
exposed an empty MIR function for a [saved method](edits/bound_method.finch).
Both small reproducers run on every change.

Set `--compiler target/debug/finchc` to
exercise a debug build of the compiler. The runner prints the seed,
counts distinct inputs once per run and preserves failing source files
and logs under `target/compiler-edits/`. CI uploads those files as
`compiler-edits`. Replay a failure with `finchc dump-clif FILE` and add
`--release` for optimized lowering.

Reduce a failure to a permanent case in
[compiler diagnostics](../crates/finchc/tests/compiler_diagnostics.rs)
or the closest feature suite. Cover the valid program next to the
rejection so the fix cannot pass by rejecting both.

## Replay one case

Use the file name without `.finch`, or `call_shapes` for the generated case.
A typo fails the test. The output identifies the suite, case, build mode
and run number. The elapsed time covers one native run and excludes the
compiler and leak scanner.

```sh
FINCH_STRESS_CASE=iterator_resume cargo test --locked -p finchc --test stress native_stress -- --exact --nocapture
FINCH_STRESS_CASE=call_shapes cargo test --locked --release -p finchc --test stress heavy_stress -- --ignored --exact --nocapture
```

To investigate an intermittent failure, set `FINCH_STRESS_RUNS` to a
positive integer. This replaces the default number of runs **per case and
build mode**. Each run starts a fresh process and must match the first
answer. The runner stops at the first failure. For example, this builds
the socket handoff program twice and starts 200 processes.

```sh
FINCH_STRESS_CASE=socket_handoff FINCH_STRESS_RUNS=100 cargo test --locked -p finchc --test stress native_stress -- --exact --nocapture
```

## Compare iterator behavior before and after optimization

Use the same source with the [MIR interpreter](../guide/src/testing-formatting-and-editors.md#checking-execution-with-finch-interpret).
From the repository root, run

```sh
cargo build --locked --release -p finchc
target/release/finchc interpret stress/iterator_resume.finch --compare --stats
target/release/finchc interpret stress/iterator_resume.finch --compare --stats --steps 1000000000 -- --heavy
```

The quick run prints `ok iterator_resume pulls=32769 checksum=134217728`.
The heavy one prints `ok iterator_resume pulls=2097153 checksum=549755813888`.
Check both the pull count and checksum. A lost alias can repeat a value
while still delivering the expected number of items. Allocation counts
can change with compiler improvements. For a short failing case, add
`--trace` to inspect the final 32 instructions. Use the native suites
for parallel workloads and operating-system interactions.

## Move or share a Rust callback handle

Each package builds a Rust crate alongside its Finch program.
They run separately from the single-file workloads.
Use `-- --heavy` for 1,000 sessions per example, or omit it for one.

```sh
finch run --release --manifest-path stress/rust_callbacks/tickets/finch.toml -- --heavy
finch run --release --manifest-path stress/rust_callbacks/feeds/finch.toml -- --heavy
cargo test --locked -p finch-rt --test sched_and_io joined_foreign_calls
```

Start with [the ticket](rust_callbacks/tickets/src/main.finch). The
[Rust worker](rust_callbacks/tickets/callbacks/src/lib.rs) calls a closure
after registration. It owns a copy of a string containing an embedded zero
and Unicode. One Finch task hands the ticket to a child, receives it back,
and checks that a second reply fails. A separate unanswered ticket must
wake its worker on final release.

Then compare [the queue](rust_callbacks/feeds/src/main.finch).
[Its Rust callback](rust_callbacks/feeds/callbacks/src/lib.rs) sends two
chunks to a synchronized receiver. Both tasks can use the same handle.
The check accepts either arrival order, requires one copy of each chunk
and verifies that mutating the initial array leaves the callback data intact.

The [package tests](../crates/finch-pkg/tests/rust_callbacks.rs) also keep
an `Rc` callback on its original thread while Finch waits for Rust. They
check that it runs and drops there, and that Rust rejects a `send_types`
entry for it. Wrapping a task-local handle in a Finch class still prevents
passing it to a child or returning it from one.

The joined-call runtime test uses one scheduler worker, one pool thread
and one queue slot.
It cancels three calls while running, queued and waiting for capacity.
Each must finish once before the task can read the result.

## Drive Rust futures from a Finch task

Run these from the repository root. Change into each package so the SDK
test can read its own `finch.toml`. The first two accept `-- --heavy` for
1,000 rounds. The Tokio example needs the Tokio 1.x dependencies in
Cargo's cache when running offline.

```sh
(cd stress/rust_callbacks/futures && finch run --release -- --heavy)
(cd stress/rust_callbacks/sdk && finch run --release -- --heavy)
(cd stress/rust_callbacks/tokio_driver && finch run --release)
```

- [Futures](rust_callbacks/futures/src/main.finch) checks borrowed text
  and bytes during cancellation, drops a consumed handle on its original
  worker, and sends two late wakes after the call has ended.
- [The SDK](rust_callbacks/sdk/src/main.finch) runs two groups of 72 timers
  per round and cancels a pending timer. A separate check lets a running
  pool job finish after the caller leaves, then counts one output drop.
- [The Tokio driver](rust_callbacks/tokio_driver/src/main.finch) checks
  the runtime context during polling and cancellation. The program prints
  `42` after using the driver again.

The [single-worker tests](../crates/finch-rt/tests/rust_futures.rs) park 48
calls at once and check that a self-waking future lets a peer run. The
[package tests](../crates/finch-pkg/tests/rust_callbacks/async_cases.rs)
also check diagnostics and timeouts. Including ignored tests runs the Tokio
example and 1,000 rounds each of tickets, feeds, futures and SDK in both
profiles. On macOS those four workloads must pass `leaks --atExit`.

```sh
cargo test --locked -p finch-rt --test rust_futures
cargo test --locked -p finch-pkg --test rust_callbacks -- --include-ignored
```

To exercise Finch Agent's real input adapter without a provider key, build
the [terminal fixture](rust_callbacks/terminal/src/main.finch) and drive it
in a private pseudo-terminal. The script times out an idle read, supplies a
new prompt, checks that queued or pasted keys cannot approve a command,
then checks that the terminal was restored.

```sh
(cd stress/rust_callbacks/terminal && finch build --release && python3 exercise.py --release)
```

To exercise the [whole agent](rust_callbacks/terminal/agent_jobs.py), build
the example and run the following commands from the repository root.

```sh
finch build --manifest-path examples/finch_agent/finch.toml --release
python3 stress/rust_callbacks/terminal/agent_jobs.py --release --runs 3
```

The test approves a literal `/bg` command and holds it until `/result 1` is
visible in the edit box. The worker must wake the screen on its own, preserve
the draft and leave Enter working. The test also checks `/jobs`, cancellation,
mistyped approval replies and terminal restoration after `/quit`.

Each session uses a temporary directory and a dummy key. It requires Python 3
and either macOS `sandbox-exec` or Linux `unshare` with permission to create
user and network namespaces. If the network isolation check fails, the
script stops before starting the agent.

See [Calling Rust async functions from Finch](../guide/src/rust-futures.md)
for the polling and cancellation rules.

## Structured concurrency and cancellation

An operation can report `.cancelled` even if it did unnecessary work or
left a child running. Check what the caller can observe at the join.
Count entries, side effects and releases as well as the final result.

| Guarantee | Start with | What the test observes |
| --- | --- | --- |
| A plain `par let` keeps an error as data. Adding `?` interrupts siblings. | [Scope tests](../crates/finch-rt/tests/sync_and_scopes.rs) and [`sibling`](rust_callbacks/profile/src/structured.finch) | A failed right child wakes a parent joining the left. The left child's cleanup finishes before the error is returned. |
| `withScope` waits for the whole tree. | [Generated executables](../crates/finchc/tests/structured_drain.rs) and [`cancel`](rust_callbacks/profile/src/structured.finch) | Stop the parent during the join. All 64 grandchildren clean up, their inherited values are correct, the saved reply is discarded and no code past that join runs. |
| A child borrows until its own scope joins. | [Borrow checks](../crates/finch-sema/tests/noncopyable_storage.rs), [scope lifetimes](../crates/finch-sema/tests/scope_escape.rs) and [two join points](../crates/finchc/tests/structured_drain.rs) | Pass two counters through helpers. Keep the outer child waiting while moving the inner counter. Reject moving the outer counter too early, including across a module boundary. |
| A token is permanent and copies share a request. | [`skipped` and `shared`](rust_callbacks/profile/src/structured.finch), [deep nesting](recursive_stacks.finch) | Skip an already cancelled body, race four callers on one token and unwind 8,192 nested boundaries. A fresh token still works. |
| A token stops only its own group. | [Selective cancellation](cancellation_boundaries.finch) | Start 32 clients and their children in one scope, then stop 16 clients. Their peers finish normally. All children clean up and each client recovers its original scoped value. |
| A fresh request can wait after mass cancellation. | [`cancelEveryone`](cancellation_boundaries.finch) | In the heavy run four aliases cancel 5,000 clients, each with its own sleeping child. Every client must join its child and finish a new timed wait with its original task-local value. |
| Timer registration starts the clock even when the reactor is busy. | [Linux timer tests](../crates/finch-rt/src/sched/poller_io_uring/linux_impl/epoll_tests.rs) and [shared timer queue](../crates/finch-rt/src/sched/timers.rs) | Hold back the first poll. Cancel one of 130 overdue timers and deliver the other 129 in bounded batches. Insert an earlier timer during a wait and cancel another from a callback. |
| A deadline or a failed child can interrupt CPU work. | [`loop` and `timeouts`](rust_callbacks/profile/src/structured.finch), [retries](../stdlib/tasks/tasks_tests.finch) and [loop exits](cancellation_boundaries.finch) | A busy parent and a busy sibling both stop. Immediate retries stop after one call. The caller regains its previous deadline. |
| A search or filter can stop before producing a match. | [Callback tests](../crates/finchc/tests/structured_drain.rs) and [`loop`](rust_callbacks/profile/src/structured.finch) | Count predicates and releases. Cancel a filter inline and behind a buffer while its consumer has received nothing. |
| A grant is released even if the body never runs. | [`mailbox` and `permits`](rust_callbacks/profile/src/pressure.finch), [partial lock acquisition](../crates/finch-rt/tests/sync_and_scopes.rs) | Withdraw queued turns, cancel during a handoff and reacquire the only permit. Check both protected values. |
| A stopped parent cannot start a child. | [`slots`](rust_callbacks/profile/src/slots.finch), [pool waits](../crates/finchc/tests/inline_par_let.rs) and [child admission](../crates/finchc/tests/structured_drain.rs) | Check `scope.spawn` and `par let` before entry. Cancel or time out behind a busy pool slot. Count captures released, attempted work and the next request. |
| Cleanup outlives a cancelled wait. | [`mixed` and `pipes`](rust_callbacks/profile/src/mixed.finch), [`groupcancel`](rust_callbacks/profile/callbacks/src/lib.rs) and [Rust wake tests](../crates/finch-runtime/src/tests.rs) | Interrupt a socket, pipe and Rust future together. Drop all 64 borrowed inputs in a cancelled Rust group. Old wakeups cannot complete a later wait. |

Run the deterministic runtime tests, then the native compiler regressions.
The [trace workloads](#trace-the-runtime) also run without a tracer.

```sh
cargo build --locked -p finch-rt
cargo test --locked -p finch-rt --lib -- sched::timers:: sched::poller_io_uring::
cargo test --locked -p finch-rt --test sync_and_scopes --test sched_and_io
cargo test --locked -p finch-sema --test scope_escape --test noncopyable_storage
cargo test --locked -p finchc --test structured_drain --test inline_par_let --test actor_cancel_cycles
FINCH_STRESS_CASE=cancellation_boundaries cargo test --locked --release -p finchc --test stress heavy_stress -- --ignored --exact --nocapture
```

For the limits of each check, see [how cancellation is verified](../docs/verification-report.md#cancellation-during-a-join).

## Check independent tasks

Tasks that share nothing should not slow each other down. The
[scaling check](../scripts/test-scaling.py) builds [one program](parallel_scaling.finch)
that repeats the same work in one task and in eight. It fails when a kind of
work takes more than four times as long with eight, in the median of nine
runs. The usual cause is a counter or a lock that the whole process shares,
or two objects on one cache line. The second depends on addresses, so a good
best run proves nothing. It needs eight cores. Two more workloads read one
`ConcurrentMap` and one `Cache` from all tasks. Their times are shown and have
no limit yet.

On Linux the script also runs the [mutex behind an actor](actor_mutex_values.finch)
30 times on one CPU and 30 times on two. It fails when the runs on two CPUs
use more than 3.5 times the CPU time. The search for unreachable actors then
keeps other tasks from a mutex. Correct builds measured 1.8 to 2.1 times. A
build with that mistake measured 7 times, although each of its runs passed.

```sh
python3 -I scripts/test-scaling.py
```

## Try every order of memory

The search for unreachable actors runs next to the program. The
[models](actor_search_model/src/main.rs) try every execution of a few small
threads, including the old values that arm64 may return for a relaxed read.
The good models must hold. The ones that are broken on purpose must fail.
They check the design and not the source of the runtime. `--quick` leaves out
the largest case, which takes half a minute.

```sh
cargo run --release --locked --manifest-path stress/actor_search_model/Cargo.toml
```

## Trace the runtime

Build the [release tools and matching runtime](../AGENTS.md#build-and-test-from-the-repository-root).
The [profiler](../scripts/profile-runtime.py) builds one Finch program
with a real Rust adapter. Each case starts a fresh process, checks its
own result and has a 60-second watchdog. No remote service is involved.

```sh
python3 -I scripts/profile-runtime.py --no-trace
python3 -I scripts/profile-runtime.py --no-trace --suite scopes --repeat 20
python3 -I scripts/profile-runtime.py --check --json target/runtime-trace.json
```

On Linux, install `strace` and run as the normal build user. To make
progress depend on a single available CPU, repeat the cancellation tests
under `taskset`. Select a CPU the current process can actually use.

```sh
cpu=$(python3 -I -c 'import os; print(min(os.sched_getaffinity(0)))')
taskset -c "$cpu" python3 -I scripts/profile-runtime.py --no-trace --suite scopes --repeat 5
```

Linux uses `epoll` when the kernel lacks `io_uring` (`ENOSYS`) or denies
access (`EPERM`). Exercise both startup paths on the same kernel. These
commands ask `strace` to return the specified error only to the fixture
and its children. Each run checks for `epoll` setup and registration,
then checks the same results and syscall limits as the default run.

```sh
for reason in ENOSYS EPERM; do
    python3 -I scripts/profile-runtime.py --epoll "$reason" --check \
        --json "target/runtime-trace-epoll-$reason.json"
done
```

Also run [`./scripts/test-epoll.sh`](../scripts/runtime_traces/README.md#test-epoll-directly)
on Linux. This tests a separately linked runtime that never tries to open
a ring. It checks both the scheduler and worker-local file operations.

On macOS, the tracing run needs permission to attach DTrace to the test
program. If required, pass `--sudo` to use `sudo -n` for DTrace alone.
Run the build and the program as your normal user. If attaching is
unavailable, use `--no-trace` for the same functional assertions.

Use the [DTrace and strace guide](../scripts/runtime_traces/README.md) for
startup, child processes, stack lifetimes and delayed timer registration.
For example, run a Mac build on a Mac with kernel probes, then run the
large cancellation and join tests on a Linux host with a Linux build.
Set `MAC_HOST` and `LINUX_HOST` to SSH destinations and `LINUX_FIXTURE`
to the local path of the matching Linux executable.

```sh
python3 -I scripts/profile-runtime.py --ssh "$MAC_HOST" \
    --executable stress/rust_callbacks/profile/target/release/runtime_profile \
    --sudo --kernel --from-exec --stack-check --check --json target/mac-kernel.json
python3 -I scripts/profile-runtime.py --ssh "$LINUX_HOST" --executable "$LINUX_FIXTURE" \
    --suite bursts --stack-check --check --json target/linux-bursts.json
```

Both runs start the program as the current user. Only DTrace gets elevated
permissions. The driver copies the executable and its tracing scripts to a
private temporary directory, checks the executable digest in the returned
report and removes the remote directory on exit.

Read the [case list and measurement notes](rust_callbacks/profile/README.md)
before comparing runs. For example, `--case mixed --case pipes` isolates
two ways a blocked child can prevent a sibling from cancelling it.
Toolchain CI runs the functional checks on all three hosts. The two Linux
jobs also run the single-CPU checks and upload `runtime-trace-<platform>`.

## Stack regression checks

The reviews of [Go](stacks/go.md), [Erlang/OTP](stacks/erlang.md) and
[OpenJDK](stacks/java.md) link the original reports to the Finch programs
that exercise the same behavior. Each review identifies which runtime
differences limit the comparison. The [larger runs](#run-larger-inputs-and-check-for-leaks)
repeat these cases under both compiler profiles. To replay one case, set
`FINCH_STRESS_CASE` to its file name without the extension.

```sh
FINCH_STRESS_CASE=stream_branches cargo test --locked -p finchc --test stress \
    heavy_stress -- --exact --ignored --nocapture
```

Run the [native sanitizer checks](../scripts/sanitizers/README.md) on
each host to repeat the stack programs with instrumented Rust code. On
Linux use `--epoll` for a separate pass with both rings disabled.

## Measure parked green threads

Build `finchc` and `finch-rt` in release mode. Then run the
[stack measurement](../scripts/test-stack-memory.py) on macOS or Linux.

```sh
python3 -I scripts/test-stack-memory.py --tasks 1536
```

The [program](stdlib/parked_tasks.finch) parks every child behind a
semaphore. In the second run each child first compresses and decompresses
three bytes. The script samples the process with `ps`, opens the gate and
checks that every child finished. It subtracts a fresh zero-child run for
each workload before dividing by the task count.

- **RSS/task** estimates resident memory per additional task. It includes
  runtime bookkeeping, allocator state and a share of the worker costs.
- **VSZ/task** estimates the virtual address space per task, including
  its guard page. The OS backs pages as the task touches them.

Use a matching compiler and runtime for comparisons. To measure an
unoptimized runtime, build `cargo build --locked -p finch-rt` and pass
`--runtime-lib target/debug/libfinch_rt.a`. Finch code stays optimized.
Page size, worker count and other activity affect the numbers. Compare
several runs on the same host before drawing conclusions.

## Run larger inputs and check for leaks

For larger inputs, run the heavy suite. By default, each case runs three
times per Finch build mode with `--heavy`. On macOS use `native_leaks` for
ordinary inputs and `heavy_leaks` for large ones. Both run each program
directly, then repeat it with the same arguments under `leaks --atExit`.
The scanner must find zero leaked bytes and the answers must match.
The scanner looks for unreachable allocations. The weak references and
release counters in the programs also detect objects kept alive too long
by a reachable reference.

```sh
cargo build --locked --release -p finchc -p finch-rt
cargo test --locked --release -p finchc --test stress heavy_stress -- --ignored --exact --nocapture
# macOS only
cargo test --locked --release -p finchc --test stress native_leaks -- --ignored --exact --nocapture
cargo test --locked --release -p finchc --test stress heavy_leaks -- --ignored --exact --nocapture
# Replay just the 5,000-client cancellation and clean shutdown check.
FINCH_STRESS_CASE=cancellation_boundaries cargo test --locked --release -p finchc --test stress heavy_leaks -- --ignored --exact --nocapture
```

To run all suites against the same sources in one test process, use
`cargo test --locked --release -p finchc --test stress -- --include-ignored --nocapture --test-threads=1`.
The defaults give 70 ordinary runs, 210 heavy runs and, on macOS,
70 reference runs paired with 70 scans per leak suite. Each suite builds
35 programs in two modes.
A separate test creates a 256 KiB frame, yields and checks both ends in each profile.
The timeout regression also checks that a timed-out program leaves no worker
process holding the test's output pipes open.

## What each test catches

| Workload | What must hold on a large run |
| --- | --- |
| [Record layout](record_layout.finch) | Check an array of unequal enum cases, field padding and the same large payload crossing a child task on either the success or the error path. |
| [Transfers and cancellation](transfer_cycles.finch) | Follow a private ring through actor construction, a consumed callback, a propagated error and sibling cancellation. Count duplicate edges and weak references as two tasks return overlapping aliases. |
| [Collection cycles](collection_cycles.finch) | Move rings through arrays, dictionary keys and values, sets and nested buffers. Hold only the buffers across a collection pass, then check the last release of each. |
| [Container cycles](container_cycles.finch) | Abandon rings that run through structs, enum payloads, optionals and closures in arrays, dictionaries and sets. Each element also owns an object with a weak reference and a mutex, text and bytes. The leak scan finds anything the collector leaves behind. |
| [Task-local cycles](local_cycles.finch) | Check progress in a loop that abandons rings with weak observers and mutexes. Retain a live ring through a child return, then count all final releases after propagation of an unread error. |
| [Actor cycles](actor_cycles.finch) | Walk two paths around each visiting ring. Verify it can be collected while the home ring it points to stays usable. Check 8,192 individual final releases across 512 rings. |
| [Shared cycles](shared_cycles.finch) | Build rings of nodes that refer to each other through mutexes and actors. Move, revive and hand on their members while the runtime looks for dead rings, with and without a large live ring. No live node may be freed, and every node is freed in the end. |
| [Mutex behind an actor](actor_mutex_values.finch) | Two tasks replace the values of a mutex while two others look for unreachable actors. The scan reaches the mutex through an idle actor and must never read a value that was freed. |
| [Calls during a search](actor_pauses.finch) | One actor holds many objects. Call it, or another actor, while the runtime looks for unreachable actors. Then abandon as many objects and take references meanwhile. Each measurement goes on until a search has freed a group that was abandoned just before, so a time without a search cannot count. Then measure how long a yield takes until such a group is freed, and check that its `Drop` ran once. `--times` prints the longest times, and those without a search to compare with. |
| [Independent actors](actor_independent.finch) | Eight actors make 640,000 increments. Each caller checks every result against its own sequence. |
| [Crowded mailbox](actor_mailbox.finch) | 320 callers compete in each of 24 waves. Each issued ticket must point back to its unique owner, even after yielding in a turn. |
| [Withdrawal](actor_withdraw.finch) | 1,536 cancelled callers leave no effects. A separate ledger checks that the 1,536 surviving callers get every ticket exactly once. The same actor can be used again. |
| [Array appends](append_ownership.finch) | Build 196,608 rows through fields, closures and local variables. Keep saved arrays intact. Check 1,024 cancellations and 2,048 final releases. |
| [Cancellation boundaries](cancellation_boundaries.finch) | Interrupt work before entry, during waits and after producing a result. Check nested deadlines and race losers. Stop `while`, range, array and stream loops after one iteration, including through `continue`. Count 3,587 drops and zero resumed cancelled bodies. |
| [Deep codecs](deep_codecs.finch) | Walk 100,000 levels of JSON (with a raised `maxDepth`), BER, DER and RESP, 100,000 dotted TOML keys and 100,000 alternating array and table pairs. Reject truncated inputs and check the size of the written document. |
| [Reusable closures](closure_reuse.finch) | Alternate 65,536 calls to two bound methods with distinct receivers. Check 65,536 spawns and 65,537 service requests. Reuse one factory after both successful and rejected service startup, then check that local updates leave the service state alone. |
| [Interrupted codecs](codec_cancel.finch) | Cancel 512 encodes and 512 decodes while user code owns the record. All 1,024 cleanups must still run. |
| [Shipping records](codec_records.finch) | Compare 32,768 shipments with literal JSON through synthesized and handwritten codecs and two writers. Distinguish an omitted field from an explicit null and reject bad nested records. |
| [Collection snapshots](collection_snapshots.finch) | Revisit 256 versions after mutation. Deletion must differ from a stored optional with value `nil`. |
| [Comparisons](comparisons.finch) | Rank 32,768 tickets by priority even when IDs differ. Verify equality, ordering and enum payloads across 524,288 comparison calls. |
| [Indexed writes](indexed_writes.finch) | Write 65,536 keys while readers hold earlier versions and append 32,768 values using the same array as input. Watch 2,048 replacements from inside finalizers. |
| [Iterator state](iterator_resume.finch) | Resume the same cursor through 20 generic adapters and a saved bookmark. Check early exits, exhaustion, an original UTF-8 snapshot and over two million pulls. |
| [Ledger import](ledger_import.finch) | Import 131,072 sales and refunds from 32 tills with one worker and four. Recover a split varint at the first 16 KiB boundary of every file. Truncated and malformed UTF-8 logs must drain workers without publishing a partial report. Uses an in-memory filesystem. |
| [Locked replies](locked_replies.finch) | Replace an array 262,144 times under two locks while six tasks read and keep it. Every owner in every task must be counted. |
| [Nested writes](nested_updates.finch) | Edit 16,384 spreadsheet pages. Evaluate the base and each index once, keep aliases intact, and preserve sibling cells when the right-hand side also edits the sheet. |
| [Numeric conversions](numeric_conversions.finch) | Exercise 4,194,304 values. Compare checked and low-bit conversions with arithmetic on a wider integer and check that inputs are evaluated once. |
| [Operand order](operand_order.finch) | Assign a variable in a later operand. The earlier one must keep the value it read, for calls, receivers, operators and literals. |
| [Optional orders](optional_orders.finch) | Trace 163,840 checkouts. Verify which arguments run, whether the quote succeeds, how `?` propagates an error, and all 131,072 releases. |
| [Recursive calls](recursive_stacks.finch) | Keep closures and return slots live across 32,768 recursive calls, park and resume 32 sibling tasks mid-descent and check mixed arguments. Cancel one token shared by up to 8,192 nested boundaries and verify cleanup order before waiting again. |
| [Native startup](stacks/native_startup.finch) | Open a file and launch captured and interactive children from different points in a deep call. Check the reply, child exit and every caller's return value. |
| [Scoped bindings](stacks/java_scoped.finch) | Let a child keep up to 32,768 shadowed bindings after the parent pops them. Check the inherited value and the parent's restored default before the last owner exits. |
| [Deep stream traversal](stacks/stream_chain.finch) | Release unopened branches, break and reopen a 32,768-stage stream, join left- and right-nested chains, and zip inputs through thousands of stages. Check all 98,305 final releases. |
| [Stream workers](stacks/stream_branches.finch) | Share a prefix across two traversals under one permit. Stop a producer early, cancel a partial batch and replay a stream with 96 deferred branches. Check that workers drain and each capture is released once. |
| [Argument passing](stacks/go_abi.finch) | Pass 32 mixed arguments through bound methods and confirm every saved value and aggregate return after suspension. |
| [Callbacks](stacks/go_callbacks.finch) | Switch to the native stack for gzip and resume caller-owned bindings after a service reply and a child join. |
| [Deferred cleanup](stacks/go_deferred.finch) | Check finalizers, aliases and weak references across normal, error and cancellation exits. |
| [Live roots](stacks/go_roots.finch) | Keep cyclic actors reachable from older segments while a child runs collection. |
| [Recursive replies](stacks/erlang_replies.finch) | Carry tracing context and outstanding replies through nested calls and propagate errors back to the caller. |
| [Nested values](stacks/erlang_terms.finch) | Check comparison, lookup, formatting, JSON and regular expressions after deep calls. |
| [Parcel handoff](parcel_handoff.finch) | Move two parcels through 16,384 nested handoffs with one worker and four. Read each reply twice while a sibling checks the original labels. Verify both final releases and all 2,048 receipt drops, including the unread half. |
| [Resource lifetimes](resource_lifetimes.finch) | 300,000 final releases invalidate weak references before `Drop`. Check 600,000 cleanup actions across success and early exits. |
| [Scope fan-out](scope_fanout.finch) | Start 16,384 children in one scope with at most 64 jobs outstanding. Verify every job's identity and its own visit count after the scope drains. Use `--batches` to run the same jobs in 128 smaller scopes. |
| [Tuples in conditions](tuple_conditions.finch) | Open 4,000 optional pairs of objects in `if let`, `guard let` and `while let`. A weak observer must see the part named `_` end with its condition and the kept part end with its owner. Check nesting, shadowing, closures and tasks. |
| [Lexical lifetimes](scope_exits.finch) | Issue 19 permits in each of 16,384 batches. A weak observer must see each permit expire before the next request. Check 311,296 releases across guards, loop exits, cursor aliases, closures and results. Separately cancel both paths through a `while let` loop and check the weak reference before the caller continues. |
| [Interrupted service calls](service_cancel.finch) | Interrupt 1,024 calls, including startup and work in progress. Check recovery and 256 orderly shutdowns. |
| [Service lifetimes](service_lifecycle.finch) | Retry startup 256 times. Check 512 replies and 512 releases while aliases disappear before shutdown or outlive the serving scope. |
| [Service mailbox](service_mailbox.finch) | Cancel 6,144 writers before their callbacks can run. In each of 32 rounds the surviving reader must still receive its reply. |
| [Socket handoff](socket_handoff.finch) | Three tasks share a TCP socket. Cancel one, deliver two distinct bytes, then read a sentinel on the same connection. Rotate the cancellation across 768 rounds with a three-slot pool and an unlimited pool. Check all 2,304 cleanups. |
| [Stable sorting](sorting.finch) | Bound comparisons on 131,072 reversed integers. Check 32,769 jobs against an independent bucket walk. Include NaNs, grapheme clusters and 256 releases when interrupted mid-sort. |
| [Stream draining](stream_drain.finch) | Check 32,768 samples from eight stations and 8,192 from 128 stations. Each station must preserve order and stay within one pending read or item. Check cleanup and semaphore reuse after 256 early breaks and 256 propagated errors. |
| [Trait dispatch](trait_dispatch.finch) | A million samples select the right methods on types with identical storage. Check bound methods and distinguish generic arguments on the receiver from those on the method. |
| [Trait erasure](trait_erasure.finch) | Reorder and narrow trait bounds on 100,000 awards. Check results through optionals, errors and parallel calls. A weak observer must clear on every iteration. |
| [Unicode](utf8_roundtrip.finch) | Independently reconstruct the bytes of every Unicode scalar. Check transcodings, JSON round trips and malformed inputs. |
| Generated calls | Resolve two overloads at the 32-parameter limit with 31 defaults and a required final label. Follow 512 forwarding calls and terminate a 128-function recursion cycle at the right function. Check all 48 optional calls with a present receiver, no calls with a missing one, and exactly 11 calls if the chain ends early. |

The service and stream programs check observable results across many
schedules. Cancellation can arrive before a task joins a queue. The
[service handoff test](../crates/finch-rt/src/sync/service/tests.rs) waits
until two callers are queued, then cancels the first after its wake and
before admission. The [semaphore tests](../crates/finch-rt/tests/sync_and_scopes.rs)
also control when a waiter can resume. The stream test deliberately fills
the current runtime's eager producers before pulling more data.

[Actor cancellation tests](../crates/finchc/tests/actor_cancel_cycles.rs)
run 43 scenarios per build mode. They run separately because some programs
**should** trap. For example, a pending
child can still return an error and release two nested turns. When that child
succeeds, the same calls must produce a deadlock diagnostic. Each
case runs in a bounded subprocess so a trap cannot terminate the test runner.
[Deadlock tests](../crates/finchc/tests/deadlocks.rs) do the same for
mutexes and mixed waits. They check that a cycle which can still end is
reported once and that a server with a stuck handler goes on. On Linux
every case also runs on a single CPU.

[Conversion tests](../crates/finchc/tests/numeric_conversions.rs) compare
1,292 native results for all 100 integer type pairs with an independent
128-bit reference calculation. Run them with
`cargo test --locked -p finchc --test numeric_conversions`.

The [multi-module test](../crates/finchc/tests/multi_module_specialization.rs)
builds a package with two sibling modules that each define a type called `Item`.
It checks 8,192 prices in both modes. Run it with
`cargo test --locked -p finchc --test multi_module_specialization`.

## Run a standalone executable

```sh
cargo build --locked --release -p finchc -p finch-rt
work=$(mktemp -d)
target/release/finchc build stress/actor_independent.finch --release \
    --runtime-lib target/release/libfinch_rt.a -o "$work/counters"
"$work/counters" --heavy --serial
"$work/counters" --heavy
```

These two commands do the same number of increments. The first uses one
task and one actor. The second splits the work over eight independent tasks
and actors. Compare repeated runs on the same machine. For compiler timings,
see the [compiler review](../docs/compiler-review.md).
