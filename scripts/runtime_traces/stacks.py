"""Observe guarded task stacks independently of the runtime's own counters."""

from collections import Counter
import os
from pathlib import Path
import re
from tempfile import TemporaryDirectory

from . import run_checked

PAGE = os.sysconf("SC_PAGE_SIZE")
SIZES = {
    "GUARD_BYTES": PAGE,
    "ROOT_BYTES": 64 * 1024 + PAGE,
    "GROWTH_BYTES": 128 * 1024 + PAGE,
}

# Each of these cases gates progress until the named number of tasks have
# started. A worker keeps up to two empty roots, which the next wave reuses.
CACHED_ROOTS = 2
WAVES = {
    "stop500": (500, 1),
    "stop5000": (5000, 1),
    "repeat5000": (5000, 3),
    "joins128": (128, 1),
    "joins5000": (5000, 1),
    "joins4x": (5000, 4),
    "mixed256": (64, 4),
    "mixed4096": (1024, 4),
}

# Each file belongs to one OS thread. A shared -f log can split a single
# call into "unfinished" and "resumed" records while another worker runs.
CALL = re.compile(r"^(mmap|munmap|mprotect)\(([^,]+), (\d+)(.*)\)\s+= (\S+)")


def linux_counts(files):
    mapped = Counter()
    released = Counter()
    guards = Counter()
    for path in files:
        with path.open() as lines:
            for line in lines:
                if not line.startswith(("mmap(", "mprotect(", "munmap(")):
                    continue
                match = CALL.match(line)
                if not match:
                    raise RuntimeError("incomplete strace mapping record")
                action, address, size, flags, result = match.groups()
                size = int(size)
                if action == "mprotect":
                    if size == PAGE and flags == ", PROT_NONE" and result == "0":
                        guards[address] += 1
                elif size in (SIZES["ROOT_BYTES"], SIZES["GROWTH_BYTES"]):
                    if result == "-1":
                        raise RuntimeError(f"{action} failed for {size} bytes")
                    # A heap allocation can have exactly the same size as a
                    # growth segment. The runtime marks its writable stacks.
                    # OS thread stacks can also use MAP_STACK but start PROT_NONE.
                    if action == "mmap" and "MAP_STACK" in flags and "PROT_WRITE" in flags:
                        mapped[result, size] += 1
                    elif action == "munmap" and result == "0":
                        released[address, size] += 1

    # Another worker can free the stack. Reused addresses need multiplicity.
    # Do not persist addresses from the trace.
    counts = Counter()
    required = Counter()
    for (address, size), n in mapped.items():
        counts[f"stack:mmap-{size}"] += n
        counts[f"stack:munmap-{size}"] += min(n, released[address, size])
        required[address] += n
    guarded = sum((required & guards).values())
    counts[f"stack:mprotect-{PAGE}"] = guarded
    return dict(counts)


def linux_stacks(command, epoll):
    with TemporaryDirectory() as directory:
        folder = Path(directory)
        tracer = ["strace", "-ff", "-qq", "-e", "trace=mmap,mprotect,munmap", "-o", folder / "vm"]
        if epoll:
            tracer.extend(["-e", f"inject=io_uring_setup:error={epoll}"])
        run_checked([*tracer, *command], command[1])
        return linux_counts(folder.glob("vm.*"))


def worker_count():
    """Return the workers that the runtime starts on this machine."""
    if hasattr(os, "sched_getaffinity"):
        return len(os.sched_getaffinity(0))
    return os.cpu_count() or 1


def check_stacks(results, linux, workers=None):
    workers = workers or worker_count()

    def total(case, operation, key):
        return results[case].get(f"stack:{operation}-{SIZES[key]}", 0)

    if linux and not total("idle", "mmap", "ROOT_BYTES"):
        raise RuntimeError("missing startup stack in strace")
    if not linux and not total("idle", "munmap", "ROOT_BYTES"):
        raise RuntimeError("missing shutdown stack in DTrace")

    for case, counts in results.items():
        if counts.get("stack:failures", 0):
            raise RuntimeError(f"{case} failed a stack syscall")
        roots = total(case, "mmap", "ROOT_BYTES")
        growth = total(case, "mmap", "GROWTH_BYTES")
        for key in ("ROOT_BYTES", "GROWTH_BYTES"):
            # Late attachment sees the initial stack's release. Starting
            # at exec can include loader unmaps of the same size. Subtract
            # the idle difference. Linux pairs addresses directly.
            offset = 0 if linux else total("idle", "munmap", key) - total("idle", "mmap", key)
            if total(case, "mmap", key) + offset != total(case, "munmap", key):
                raise RuntimeError(f"{case} has unmatched {key} stack mappings")
        if total(case, "mprotect", "GUARD_BYTES") < roots + growth:
            raise RuntimeError(f"{case} has missing guards")
        if case in WAVES:
            width, waves = WAVES[case]
            if roots < (width - CACHED_ROOTS * workers) * waves:
                raise RuntimeError(f"{case} observed only {roots} root mappings")
        if case == "stacks" and not growth:
            raise RuntimeError("deep descent never linked a segment")
        if case == "tails" and (growth or roots > total("idle", "mmap", "ROOT_BYTES") + 4):
            raise RuntimeError("tail recursion grew the stack or created too many tasks")
        print(f"{case}: {roots} starting stacks, {growth} growth segments, {PAGE} byte guard")
    print("Stack lifetime checks passed.")
