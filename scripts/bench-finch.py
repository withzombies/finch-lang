#!/usr/bin/env python3
"""Compare two release compilers or two runtimes using identical Finch workloads."""

import argparse
import json
import os
from pathlib import Path
import signal
from statistics import median
import subprocess
import sys
import tempfile
import time


ROOT = Path(__file__).resolve().parent.parent
ARCHIVER = ROOT / "examples/web_archiver"
CRAWLER = ARCHIVER / "src/crawler.finch"


def fixtures():
    # Cloning the callee body per call used to multiply these two costs.
    body = "".join(f"    let x{i} = value + {i}\n" for i in range(600))
    calls = "".join(f"    let y{i} = apply({i})\n" for i in range(1000))
    yield "repeated calls", (
        f"func apply(_ value: Int) -> Int {{\n{body}    return x599\n}}\n"
        f"func main() {{\n{calls}    print(y999)\n}}\n"
    )

    # Keep this small enough that the baseline can enumerate its selectors.
    defaults = "".join(f"item{i}: Int = {i}, " for i in range(15))
    yield "default labels", (
        f"func read({defaults}at: Int) -> Int {{ at }}\n"
        f"func read({defaults}from: Int) -> Int {{ from }}\n"
        "func main() { print(read(at: 1)) }\n"
    )

    # Omitting one trailing default should not allocate a matrix for the
    # entire required prefix. A backwards assignment chain tests the cost of
    # propagating a late write to earlier reads in a loop.
    count = 512
    params = "".join(f"p{i}: Int, " for i in range(count))
    arguments = ", ".join(f"p{i}: {i}" for i in range(count))
    yield "required labels", (
        f"func read({params}extra: Int = 0) -> Int {{ p0 + extra }}\n"
        f"func main() {{ print(read({arguments})) }}\n"
    )
    slots = "".join(f"    var x{i} = 0\n" for i in range(count))
    writes = "".join(f"        x{i} = x{i + 1}\n" for i in range(count - 1))
    yield "loop assignments", (
        f"func shift(_ value: Int) -> Int {{\n{slots}    for i in 0..<{count} {{\n"
        f"{writes}        x{count - 1} = value\n    }}\n    return x0\n}}\n"
        "func main() { print(shift(17)) }\n"
    )

    # The last stage actually spawns. Its use of the callback must propagate
    # through every forwarding helper even when their source order is reversed.
    count = 640
    chain = "".join(
        f"func stage{i}(_ job: () -> Void) {{ stage{i + 1}(job) }}\n"
        for i in range(count)
    )
    yield "callback forwarding", (
        chain
        + f"func stage{count}(_ job: () -> Void) {{ withScope {{ scope in scope.spawn(job) }} }}\n"
        + "func main() { stage0({ print(1) }) }\n"
    )

    # Include the absent case. An analysis that walks the receiver again
    # for the skipped path doubles its work at each additional link.
    calls = "?.again()" * 20
    yield "optional calls", (
        "struct Tag { let id: Int }\n"
        "impl Tag { func again() -> Tag? { .some(self) } }\n"
        f"func walk(_ t: Tag?) -> Tag? {{ t{calls} }}\n"
        "func main() { precondition(walk(.some(Tag(id: 4)))?.id == .some(4))\n"
        "    precondition(walk(nil).isNone) }\n"
    )

    # Separate cycle detection on a pure chain from propagating a suspension.
    for length, parks in [(1400, False), (200, True)]:
        helpers = "".join(
            f"func f{i}() -> Int {{ f{i + 1}() }}\n" for i in range(length)
        )
        source = "import tasks\nimport time\n" if parks else ""
        leaf = "tasks.sleep(time.Duration.milliseconds(1))\n    return 42" if parks else "42"
        source += "func main() { print(f0()) }\n" + helpers
        source += f"func f{length}() -> Int {{ {leaf} }}\n"
        yield ("parking chain" if parks else "pure chain"), source


def compiler_inputs(directory, runtime):
    for name, source in fixtures():
        path = directory / (name.replace(" ", "_") + ".finch")
        path.write_text(source, encoding="utf-8")
        yield name, ["check", "--no-cache", path]

    app = ARCHIVER
    yield "archiver check", ["check", "--no-cache", app]
    yield "archiver MIR dump", ["dump-mir", app]
    yield "archiver build", [
        "build", "--no-cache", app, "--runtime-lib", runtime, "-o", directory / "archiver"
    ]


def edit_trace(path):
    """Replay a file open and six edits, including introducing and fixing a typo."""
    source = CRAWLER.read_text(encoding="utf-8")
    document = {"uri": CRAWLER.as_uri()}

    def frame(method, params, request_id=None):
        request = {"jsonrpc": "2.0", "method": method, "params": params}
        if request_id is not None:
            request["id"] = request_id
        body = json.dumps(request, ensure_ascii=False).encode()
        return f"Content-Length: {len(body)}\r\n\r\n".encode() + body

    trace = bytearray(frame("initialize", {"capabilities": {}, "rootUri": ARCHIVER.as_uri()}, 1))
    trace += frame("initialized", {})
    trace += frame("textDocument/didOpen", {
        "textDocument": dict(document, languageId="finch", version=1, text=source)
    })
    for version in range(2, 8):
        edit = source + f"\n// revision {version}\n"
        if version == 4:
            edit += "func checkEdit() -> Int { missingPageCount }\n"
        trace += frame("textDocument/didChange", {
            "textDocument": dict(document, version=version), "contentChanges": [{"text": edit}]
        })
    trace += frame("shutdown", None, 2) + frame("exit", None)
    path.write_bytes(trace)


def check_diagnostics(output):
    """An editor that skips checking the broken revision must fail the benchmark."""
    diagnostics = []
    while header := output.readline():
        name, _, length = header.partition(b":")
        if name.lower() != b"content-length" or output.readline().strip():
            raise ValueError(f"unexpected LSP frame: {header!r}")
        response = json.loads(output.read(int(length)))
        if "error" in response:
            raise ValueError(response["error"])
        if response.get("method") != "textDocument/publishDiagnostics":
            continue
        report = response["params"]
        if report["uri"] == CRAWLER.as_uri():
            diagnostics.append(report["diagnostics"])
        elif report["diagnostics"]:
            raise ValueError(report)
    counts = [len(d) for d in diagnostics]
    if counts != [0, 0, 0, 1, 0, 0, 0]:
        raise ValueError(f"expected one diagnostic at revision 4 only, got counts {counts}")
    error = diagnostics[3][0]
    if error.get("severity") != 1 or "missingPageCount" not in error.get("message", ""):
        raise ValueError(f"expected an error about missingPageCount at revision 4, got {error!r}")
    return diagnostics


def runtime_inputs(directory, mode, compiler, archives):
    # Compile outside the timed region. Keep the source, compiler and options
    # fixed so a change in generated code cannot hide a runtime regression.
    cases = {
        "streams": [("stream_drain", ["--wide"])],
        "scopes": [
            ("scope_fanout", ["--heavy", "--batches"]),
            ("scope_fanout", ["--heavy"]),
        ],
        "actors": [
            ("actor_independent", ["--serial"]),
            ("actor_independent", []),
            ("actor_mailbox", ["--heavy"]),
            ("actor_withdraw", ["--heavy"]),
        ],
    }[mode]
    for name, args in cases:
        binaries = []
        for index, archive in enumerate(archives):
            out = directory / f"{name}-{index}"
            if not out.exists():
                subprocess.run(
                    [compiler, "build", ROOT / "stress" / f"{name}.finch",
                     "--release", "--no-cache", "--runtime-lib", archive, "-o", out],
                    cwd=ROOT, check=True, stdout=subprocess.DEVNULL, timeout=120,
                )
            binaries.append(out)
        label = name
        if "--serial" in args:
            label = "actor_serial"
        if "--batches" in args:
            label = "scope_batches"
        yield label, binaries, args


def collection_inputs(directory, compilers, runtime):
    # Here we are measuring the code generated by two compilers. Both
    # executables link the same runtime. Compile just once per compiler.
    binaries = []
    for i, compiler in enumerate(compilers):
        out = directory / f"collections-{i}"
        subprocess.run(
            [compiler, "build", ROOT / "scripts/bench-collections.finch",
             "--release", "--no-cache", "--runtime-lib", runtime, "-o", out],
            cwd=ROOT, check=True, stdout=subprocess.DEVNULL, timeout=120,
        )
        binaries.append(out)
    for mode in ("local", "field", "box", "capture", "read"):
        yield f"append {mode}", binaries, [f"--{mode}"]
    yield "dictionary writes", binaries, ["--dictionary"]
    yield "row width 16", binaries, ["--rows"]
    yield "row width 4096", binaries, ["--rows", "--wide"]
    yield "sort reverse", binaries, ["--sort"]
    yield "sort predicate", binaries, ["--sort", "--custom"]
    yield "sort presorted", binaries, ["--sort", "--custom", "--ascending"]


def deadline(_signum, _frame):
    raise TimeoutError("the measured process ran for over 120 seconds")


def check_compiler(action, binary, errors, output, warmup):
    if action == "dump-mir":
        # Validate each compiler's warmup. Keep large dumps off the filesystem
        # during timing so the measured work stays the same as before.
        if warmup:
            dump = output.read()
            if not (dump.startswith(b"module ") and b"bb0:" in dump and dump.endswith(b"}\n")):
                raise ValueError("expected a complete MIR module with a basic block")
        return None
    errors.seek(0)
    status = errors.read().rstrip().split(b"\n")[-1]
    prefix = b"checked `" if action == "check" else b"built `"
    if not status.startswith(prefix):
        raise ValueError(f"missing {action} confirmation, last stderr line was {status[:200]!r}")
    if binary is not None and not (
        binary.is_file() and binary.stat().st_size and os.access(binary, os.X_OK)
    ):
        raise ValueError(f"build did not create an executable at {binary}")
    return status


def measure(executable, args, native, trace, *, warmup):
    action = None if native or trace else args[0]
    # Never accept an executable left behind by the previous compiler.
    binary = args[args.index("-o") + 1] if action == "build" else None
    if binary is not None:
        binary.unlink(missing_ok=True)
    capture = native or trace or (action == "dump-mir" and warmup)
    # A pipe could fill while wait4 is waiting for the process to exit.
    with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors, \
            open(trace or os.devnull, "rb") as input_file:
        start = time.perf_counter()
        with subprocess.Popen(
            [executable, *args], cwd=ROOT, stderr=errors, stdin=input_file,
            stdout=output if capture else subprocess.DEVNULL,
        ) as proc:
            signal.alarm(120)
            try:
                _, status, usage = os.wait4(proc.pid, 0)
            except BaseException:
                proc.kill()
                raise
            finally:
                signal.alarm(0)
            elapsed_ms = (time.perf_counter() - start) * 1000
            proc.returncode = os.waitstatus_to_exitcode(status)
            output.seek(0)
            if proc.returncode:
                errors.seek(0)
                sys.stderr.buffer.write(errors.read())
                raise subprocess.CalledProcessError(proc.returncode, proc.args)
        if trace:
            result = check_diagnostics(output)
        elif native:
            if errors.tell():
                errors.seek(0)
                raise ValueError(f"unexpected stderr: {errors.read()!r}")
            result = output.read()
            if not result.startswith(b"ok ") or len(result.splitlines()) != 1:
                raise ValueError(f"unexpected stress output: {result!r}")
        else:
            result = check_compiler(action, binary, errors, output, warmup)
    # Linux reports KiB, macOS reports bytes.
    peak_mib = usage.ru_maxrss / (2**20 if sys.platform == "darwin" else 1024)
    return elapsed_ms, peak_mib, result


def compare(name, tools, args, runs, native=False, trace=None):
    times = [[], []]
    peaks = [[], []]
    reference = None
    # Round zero warms both binaries without contributing to the medians.
    for run in range(runs + 1):
        for i in ((0, 1) if run % 2 == 0 else (1, 0)):
            try:
                ms, mib, result = measure(tools[i], args, native, trace, warmup=run == 0)
            except ValueError as error:
                raise SystemExit(f"{name} ({tools[i]}): {error}") from error
            if reference is not None and reference != result:
                raise ValueError(f"{name} changed result: {reference!r} vs {result!r}")
            reference = result
            if run:
                times[i].append(ms)
                peaks[i].append(mib)
    old, new = map(median, times)
    before, after = map(median, peaks)
    old_mad, new_mad = (
        median(abs(ms - center) for ms in samples)
        for samples, center in zip(times, (old, new))
    )
    print(f"{name:20} {old:10.2f} {new:10.2f} {old/new:8.2f}x {before:10.1f} {after:10.1f}"
          f" {old_mad:9.2f} {new_mad:9.2f}",
          flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["compiler", "collections", "actors", "scopes", "streams", "lsp"])
    parser.add_argument("baseline", type=Path, help="saved finchc, finch-lsp or libfinch_rt.a")
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path, default=ROOT / "target/release/libfinch_rt.a")
    parser.add_argument("--lsp", type=Path, default=ROOT / "target/release/finch-lsp")
    parser.add_argument("--runs", type=int, default=9, help="timed samples per executable")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("runs must be positive")
    baseline = args.baseline.resolve(strict=True)
    # A saved compiler or runtime comes from other sources on purpose.
    os.environ["FINCH_ALLOW_OTHER_RUNTIME"] = "1"
    signal.signal(signal.SIGALRM, deadline)
    print(f"Medians over {args.runs} runs per executable. MAD is median absolute deviation in ms. "
          "Peak RSS from wait4 can include a child's peak, such as the linker.")
    print(f"{'Workload':20} {'Old ms':>10} {'New ms':>10} {'Speedup':>9} {'Old MiB':>10} {'New MiB':>10}"
          f" {'Old MAD':>9} {'New MAD':>9}")
    with tempfile.TemporaryDirectory(prefix="finch-bench-") as temp:
        directory = Path(temp)
        if args.mode == "lsp":
            trace = directory / "edits.lsp"
            edit_trace(trace)
            compare("archiver edits", [baseline, args.lsp.resolve(strict=True)], ["--stdio"],
                    args.runs, trace=trace)
            return
        compiler = args.compiler.resolve(strict=True)
        runtime = args.runtime_lib.resolve(strict=True)
        if args.mode == "compiler":
            for name, command in compiler_inputs(directory, runtime):
                compare(name, [baseline, compiler], command, args.runs, native=False)
        else:
            if args.mode == "collections":
                inputs = collection_inputs(directory, [baseline, compiler], runtime)
            else:
                inputs = runtime_inputs(directory, args.mode, compiler, [baseline, runtime])
            for name, tools, command in inputs:
                compare(name, tools, command, args.runs, native=True)


if __name__ == "__main__":
    main()
