# Trace Finch on macOS and Linux

Start in the repository root with the [release tools and matching runtime](../../AGENTS.md#build-and-test-from-the-repository-root).
Run the [driver](../profile-runtime.py) as your normal user. The first
command builds one program with a Rust adapter. Each case runs in its
own process, checks its result and exits. The driver adds an idle sample
to every selection. The [workload list](../../stress/rust_callbacks/profile/README.md)
describes the expected results.

```sh
python3 -I scripts/test-runtime-traces.py
python3 -I scripts/profile-runtime.py --no-trace
fixture=stress/rust_callbacks/profile/target/release/runtime_profile
python3 -I scripts/profile-runtime.py --executable "$fixture" --no-trace --suite bursts
```

Pass `--case tails --case forks` for recursion, `--suite scopes` for
cancellation or `--suite bursts` for the large waves. Omitting the
selection runs all cases except the large waves. Run `--no-trace`
with `--repeat 20` to look for timing issues without a tracer.

## Linux

Install `strace`. The summary uses `strace -f -c` to include startup,
workers and child processes. The second command makes only the traced
program see an unavailable ring. Repeat with `EPERM` for denied access.

```sh
python3 -I scripts/profile-runtime.py --executable "$fixture" \
    --check --stack-check --json target/runtime-trace.json
python3 -I scripts/profile-runtime.py --executable "$fixture" \
    --epoll ENOSYS --check --stack-check --json target/epoll.json
```

`--check` verifies the forced fallback by requiring a ring setup attempt,
an epoll instance, at least one registration and no ring entries. On the
default run it also repeats `late` and `groupcancel` with a delayed return
from `write`. This widens the interval between waking the reactor and
finishing timer registration.

### Test epoll directly

Run `./scripts/test-epoll.sh` on Linux. It builds a separate runtime in
`target/test-epoll` with `finch-rt/test-epoll` enabled. Both the scheduler
and the thread-local file helpers bypass ring creation. The system setting,
normal release runtime and original fixture stay unchanged.

The script runs Rust runtime tests, the default and large Finch workloads,
single-CPU I/O and cancellation checks, ten standard library suites and
the socket, resource and cancellation stress programs. Only tests that
directly require an active ring are reserved for the normal build.
The `rearm` workload times out a socket read and retries on the same
connection. The trace must show registrations beyond the idle wake
descriptor and at least one wait. The two `runtime-trace-epoll-direct*.json`
reports must have zero `io_uring_*` syscalls, including in worker threads.

For an existing binary pass `--expect-backend epoll` to enforce that
condition, or `--expect-backend io_uring` to require real setup and use.
Neither option injects errors. Keep the `--epoll ENOSYS` and `--epoll EPERM`
runs on the ordinary build to check the transition after a failed setup.

## macOS

Run DTrace by itself on a test Mac. During one kernel trace, the host
stopped responding and its watchdog restarted it. A safety suite was
compiling at the same time. The trace failed to attach before the
selected Finch workload began. The cause of the stall is unresolved.
Use `--no-trace` when checking the programs on a working Mac.

The profiler takes an exclusive lock on the Mac running DTrace. A second
trace, `verify-unsafe.sh`, `verify-kani.sh` and `test-sanitizers.py` decline
to start while that lock is held. A safety run also prevents a trace
from starting. The lock covers these scripts across checkouts under one
account. It cannot prevent stalls inside macOS or see unrelated commands.
If a tracer stops responding, check the host before starting another run.

The [library probes](library.d) attach after the fixture reports ready.
On a host with the syscall and Mach trap providers, [kernel probes](kernel.d)
can observe the same interval. To include startup and subprocesses, use
[the launcher probes](from-exec.d). Leave off `--sudo` if your user can
run DTrace directly. With `--sudo` only DTrace runs through `sudo -n`.
The fixture, its children and its files belong to your user in every mode.

```sh
python3 -I scripts/profile-runtime.py --executable "$fixture" --sudo \
    --check --json target/library.json
python3 -I scripts/profile-runtime.py --executable "$fixture" --sudo \
    --kernel --check --stack-check --json target/kernel.json
python3 -I scripts/profile-runtime.py --executable "$fixture" --sudo \
    --kernel --from-exec --check --stack-check --json target/exec.json
```

The launcher waits for DTrace to attach before starting Finch. Only
the fixture and its descendants contribute to syscall totals. `child:read`
is already included in `read`. Likewise `kevent:wait` and `kevent:change`
describe calls included in `kevent`. Compare each operation with `idle`
using the same tracer on the same machine. The driver rejects dropped
records and missing kernel events. If the providers are unavailable,
use the library probes or functional checks.

### Force a timer to finish before registration returns

Use this only with the trusted, unstripped profile fixture on a Mac that
permits DTrace's `-w` actions. This opt-in test runs an extra pass for
each of the two cases. [The probe](timer-race.d) pauses the first 3 ms
timer return in the fixture for 12 ms with `chill`. It matches the
callback by request identity and checks that the callback finished
before the register call returned. A missing symbol, missed ordering
or failed Finch assertion fails the run. The JSON keeps these observations
under `timer_race`, separate from ordinary syscall counts.

```sh
python3 -I scripts/profile-runtime.py --executable "$fixture" --sudo \
    --case late --case groupcancel --timer-race --check --json target/timers.json
```

## Check linked stacks

`--stack-check` verifies a guard page on each new 64 KiB root and
128 KiB growth segment. Reservation sizes include one host page.
`stacks` must link a segment. `tails` must finish without linking one.
The burst checks wait for a known number of children so that a trace
missing most allocations cannot pass.

- [Linux](stacks.py) takes a second trace with `strace -ff`. It recognizes
  writable `MAP_STACK` mappings and matches guards and releases by address
  across workers. It counts reuse of the same address. Unrelated heap
  mappings can have exactly the same size.
- [macOS](stacks.d) checks the guard at the base returned to the allocating
  thread. Releases may happen on another worker. Compare totals by size,
  allowing the same startup or shutdown difference seen in `idle`. This
  checks balance in aggregate and cannot establish each mapping's lifetime.

The JSON keeps counts and sizes. Raw addresses stay out of the report.
Mapping counts are cumulative. Use the [parked task measurement](../../stress/README.md#measure-parked-green-threads)
to estimate resident memory.

## Run on a second host

Use a local `--executable` built for the destination's OS and architecture.
The host needs Python 3.9 or newer, `tar`, the relevant tracer and the
program's shared libraries. The [SSH runner](remote.py) uses noninteractive
SSH, stages the binary and scripts in a private temporary directory, runs
the tests and removes the directory on exit. The JSON path is local.
The runner checks the tested executable's SHA-256 against the input file.

```sh
python3 -I scripts/profile-runtime.py --ssh "$HOST" --executable "$fixture" \
    --suite bursts --check --stack-check --json target/remote-bursts.json
```

Add `--kernel --from-exec` and, if needed, `--sudo` for a Mac. For a manual
copy, keep `profile-runtime.py` and the `runtime_traces/` directory next to
each other. Run the driver with `--executable` on the destination.
