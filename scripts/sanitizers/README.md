# Native sanitizer checks

Run on the target host with Python 3.9+, a C compiler and the usual
[Finch build dependencies](../../guide/src/getting-started.md). The macOS
control also uses the system libcurl headers. From the repository root run

```sh
rustup toolchain install nightly-2026-08-21 --profile minimal --component rust-src
cargo build --release --locked -p finch-pkg -p finchc
python3 -I scripts/test-sanitizers.py --sanitizer address --compiler
python3 -I scripts/test-sanitizers.py --sanitizer thread
```

On Linux, add `--epoll` to build `finch-rt/test-epoll` with ring support
disabled. `--target-dir` selects the Cargo cache and log directory. By
default each sanitizer and backend gets its own directory under
`target/sanitizers`. Override the tools with `--finch`, `--finchc` or
`--toolchain`. Set `CARGO_BUILD_JOBS` to change the default of three.

On macOS run the [DTrace checks](../runtime_traces/README.md#macos)
separately. The scripts check for overlap on the destination machine.

Each run rebuilds Rust's standard library as needed for the host target.
It runs the ABI, SDK and runtime library tests, runtime integration tests
and the compiler's native execution doctest. `--compiler` adds the other
compiler library tests. The driver compares Rust test names and totals
with each executable's `--list` output. The bindgen archive cache test
runs under the selected sanitizer and builds its standalone sample with
ordinary Cargo settings. The driver runs every [stack program](../../stress/stacks)
and the [ownership and cancellation cases](../test-sanitizers.py) with both
default and heavy inputs. These include cycles that cross closures, task
results and collection buffers, as well as actor mailboxes, failed service
startup, resource cleanup and socket handoffs. Each run must produce the
expected single summary line. The driver then runs the ordinary and burst
[runtime workloads](../runtime_traces/README.md) without tracing.

The runtime and the generated Rust callback archive use the same dev
profile, target and sanitizer. [shim-cargo](shim-cargo) runs only inside
a temporary copy of the profile fixture. [cc](cc) links Finch programs
with the selected nightly's compiler-rt. The Rust code is instrumented.
These checks cannot detect every access in machine code emitted by Finch.

## Planted leaks

LeakSanitizer drops a leak whose stack it cannot read, and green threads
have stacks of their own. An address run therefore starts with two
[leaks on purpose](../../crates/finch-rt/tests/planted_leaks.rs), one on a
green thread and one on a thread of the runtime. It stops if the tool does
not report both. Do not link a leak checker with an ordinary runtime
archive. That runtime does not announce its stack switches, and the tool
then reports nothing at all. `fast_unwind_on_malloc=0` helps in that case,
but on Linux the stress programs then took 5 to 9 times as long.

## macOS libcurl control

AddressSanitizer runs with leak and stack-use-after-return detection.
The driver runs the local HTTP exchange test separately and compares it
with [a C program](curl-init.c) that initializes and cleans up libcurl
without making a request. Both run up to 15 times because the system
allocation is intermittent. Each stops at the first finding.

The driver reports a separate macOS finding only for one 64-byte
allocation with matching dispatch and system frames through
`curl_global_init` in both programs. The HTTP test must also pass.
An unmatched finding, a different leak or a failing test fails the run.
No suppression file is used. Keep the per-run directory printed at startup
for the unmodified `curl-control-*.log` and `curl-finch-*.log` reports.
Run `python3 -I scripts/sanitizers/test_driver.py` to check the report
matching and test accounting in isolation.
