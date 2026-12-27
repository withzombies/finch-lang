#!/usr/bin/env python3
"""Test Finch's runtime, linked stacks and Rust callbacks under a nightly Rust sanitizer."""

import argparse
from contextlib import suppress
import json
import os
from pathlib import Path
import re
import resource
import shutil
import signal
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from runtime_traces.host_lock import macos_run


ROOT = Path(__file__).resolve().parents[1]
SUPPORT = ROOT / "scripts/sanitizers"
PROFILE = ROOT / "stress/rust_callbacks/profile"
CURL_TEST = "native_http_exchange_real_libcurl_local_server"
# Leaks on purpose in crates/finch-rt/tests/planted_leaks.rs.
PLANTED = ("on_a_green_thread", "on_a_runtime_thread")
DOCTEST = "doctest::tests::doctest_run_mode_executes_wrapped_and_main_blocks"
COMPILER = (
    "finch-diagnostics", "finch-text", "finch-syntax", "finch-sema",
    "finch-mir", "finch-interp", "finch-codegen", "finch-lint", "finch-fmt",
    "finch-bindgen", "finch-project",
)


def command(log, argv, env, timeout=300, *, cwd=ROOT, probe=False, cargo_json=False):
    """Capture raw evidence and stop the process group if a test gets stuck."""
    print(f"Running {log.stem}", flush=True)
    with log.open("wb") as output, subprocess.Popen(
        argv, cwd=cwd, env=env, start_new_session=True, stdout=output,
        stderr=None if cargo_json else subprocess.STDOUT,
    ) as child:
        try:
            status = child.wait(timeout=timeout)
        finally:
            if child.poll() is None:
                with suppress(ProcessLookupError):
                    os.killpg(child.pid, signal.SIGKILL)
    text = log.read_text(errors="replace")
    if status and not (probe and status == 23):
        raise RuntimeError(f"{log} exited with status {status}\n{text[-4000:]}")
    return status, text


def curl_signature(text):
    """Accept only the single known dispatch allocation during curl_global_init."""
    if (
        text.count("ERROR:") != 1
        or "ERROR: LeakSanitizer: detected memory leaks" not in text
        or text.count(" leak of ") != 1
        or "Direct leak of 64 byte(s) in 1 object(s) allocated from:" not in text
        or text.count("SUMMARY:") != 1
        or "SUMMARY: AddressSanitizer: 64 byte(s) leaked in 1 allocation(s)." not in text
    ):
        return None
    # Keep every symbol, offset and image up through libcurl, discarding
    # only absolute addresses. The C and Rust callers beneath it will differ.
    frames = []
    for index, frame in re.findall(r"^ +#(\d+) 0x[0-9a-fA-F]+ in (.+)$", text, re.M):
        if int(index) != len(frames):
            return None
        frames.append(frame)
        if frame.startswith("curl_global_init+"):
            break
    names = [frame.split("+")[0] for frame in frames]
    if (
        names[:6] != [
            "calloc", "_malloc_type_calloc_outlined", "_dispatch_continuation_alloc_from_heap",
            "_dispatch_apply_with_attr_f", "dispatch_apply", "dispatch_apply",
        ]
        or names[-4:] != [
            "SCDynamicStoreCopyProxiesWithOptions", "Curl_macos_init", "global_init", "curl_global_init",
        ]
        or "libdispatch.dylib:" not in frames[2]
        or "libcurl.4.dylib:" not in frames[-1]
    ):
        return None
    return frames


def check_results(log, text, expected, total):
    """Require a complete libtest report, including the selected test names."""
    passed = re.findall(r"^test (.+?)(?: - should panic)? \.\.\. ok$", text, re.M)
    summary = (
        f"test result: ok. {len(expected)} passed; 0 failed; 0 ignored; "
        f"0 measured; {total - len(expected)} filtered out;"
    )
    if (total and not expected) or sorted(passed) != sorted(expected) or summary not in text:
        raise RuntimeError(f"Expected {len(expected)} of {total} Rust tests to pass in {log}")


def curl_check(test, env, logs, work, total):
    """Compare independent processes. A successful retry cannot erase a finding."""
    control = work / "curl-init"
    command(logs / "curl-build.log", [
        SUPPORT / "cc", "-g", "-o", control, SUPPORT / "curl-init.c", "-lcurl",
    ], env)

    def observe(label, cmd):
        # libdispatch retains this allocation intermittently on process exit.
        for i in range(1, 16):
            log = logs / f"{label}-{i}.log"
            status, text = command(log, cmd, env, 30, probe=True)
            if label == "curl-finch":
                check_results(log, text, {CURL_TEST}, total)
            if status:
                frames = curl_signature(text)
                if not frames:
                    raise RuntimeError(f"Unexpected sanitizer report in {log}")
                return frames
        return None

    baseline = observe("curl-control", [control])
    actual = observe("curl-finch", [test, "--exact", CURL_TEST])
    if actual != baseline:
        raise RuntimeError(f"libcurl reports differ, inspect {logs}/curl-*.log")
    if actual:
        print(f"macOS finding: 64 bytes in Curl_macos_init in both processes. See {logs}.")
    return bool(actual)


def planted_check(test, env, logs):
    """The tool must report a leak from each kind of stack. It drops reports
    without a usable stack, so a tool that cannot follow ours finds nothing."""
    for name in PLANTED:
        log = logs / f"planted-{name}.log"
        status, text = command(log, [test, "--ignored", "--exact", name], env, 60, probe=True)
        if status != 23 or "leak of 7777 byte(s) in 1 object(s)" not in text:
            raise RuntimeError(f"The sanitizer missed a planted leak, see {log}")
        print(f"The leak {name.replace('_', ' ')} was reported.")


def test_binaries(log, packages, env, flags, integrations=False):
    # Use this invocation's artifacts. Other runs can share the Cargo cache.
    args = ["cargo", "test", *flags, "--no-run", "--lib", "--message-format=json-render-diagnostics"]
    if integrations:
        args.append("--tests")
    for package in packages:
        args.extend(["-p", package])
    _, output = command(log, args, env, 3600, cargo_json=True)
    binaries = {}
    for line in output.splitlines():
        event = json.loads(line)
        if event["reason"] == "compiler-artifact" and event["profile"]["test"] and event["executable"]:
            name = event["target"]["name"]
            binaries[name] = (Path(event["executable"]), Path(event["manifest_path"]).parent)
    required = {name.replace("-", "_") for name in packages}
    if integrations:
        required.update(path.stem for path in (ROOT / "crates/finch-rt/tests").glob("*.rs"))
    missing = required - binaries.keys()
    if missing:
        raise RuntimeError(f"Cargo omitted test executables {sorted(missing)} in {log}")
    return binaries


def run_tests(binaries, args, env, link, logs, work):
    system_leak = False
    for name, (test, cwd) in sorted(binaries.items()):
        # Test binaries are already instrumented. A nested cargo build such as
        # bindgen's archive cache fixture uses the toolchain's ordinary std.
        run = (link if name == "finchc" else env).copy()
        for key in ("RUSTFLAGS", "CARGO_TARGET_DIR", "CARGO_INCREMENTAL", "CARGO_PROFILE_DEV_OPT_LEVEL",
                    "CARGO_PROFILE_DEV_DEBUG", "CARGO_PROFILE_TEST_OPT_LEVEL", "CARGO_PROFILE_TEST_DEBUG"):
            run.pop(key, None)
        listing = logs / f"{name}-list.log"
        _, text = command(listing, [test, "--list"], run, cwd=cwd)
        expected = set(re.findall(r"^(.+): test$", text, re.M))
        total = len(expected)
        if not re.search(rf"^{total} tests?, 0 benchmarks?$", text, re.M):
            raise RuntimeError(f"Incomplete Rust test inventory in {listing}")
        if not total:
            print(f"{name} lists no tests on this host.")
        options = ["--test-threads=2"]
        if name == "batteries_sys_test" and sys.platform == "darwin" and args.sanitizer == "address":
            if CURL_TEST not in expected:
                raise RuntimeError(f"Missing HTTP test in {listing}")
            system_leak = curl_check(test, link, logs, work, total)
            options.extend(["--skip", CURL_TEST, "--exact"])
            expected.remove(CURL_TEST)
        if name == "finchc":
            if DOCTEST not in expected:
                raise RuntimeError(f"Missing native execution doctest in {listing}")
            if not args.compiler:
                options = ["--exact", DOCTEST]
                expected = {DOCTEST}
        log = logs / f"{name}.log"
        _, text = command(log, [test, *options], run, 900, cwd=cwd)
        check_results(log, text, expected, total)
    return system_leak


def rust_tests(args, flags, runtime_flags, env, link, logs, work):
    runtime = test_binaries(
        logs / "runtime-build.jsonl", ["finch-abi", "finch-rt", "finch-runtime"],
        env, runtime_flags, integrations=True,
    )
    planted, _ = runtime.pop("planted_leaks")
    if args.sanitizer == "address":
        planted_check(planted, env, logs)
    system_leak = run_tests(runtime, args, env, link, logs, work)
    packages = ["finchc"]
    if args.compiler:
        packages.extend(COMPILER)
    compiler = test_binaries(logs / "compiler-build.jsonl", packages, env, flags)
    run_tests(compiler, args, env, link, logs, work)
    return system_leak


# Each program checks an observable result. A clean process exit alone
# would miss a skipped destructor, lost callback or undelivered error.
OWNERSHIP_CASES = (
    "actor_cycles", "actor_mailbox", "actor_mutex_values", "actor_withdraw", "cancellation_boundaries",
    "collection_cycles", "local_cycles", "parcel_handoff", "resource_lifetimes",
    "scope_exits", "service_cancel", "service_lifecycle", "shared_cycles",
    "socket_handoff", "transfer_cycles",
)


def native_programs():
    stress = ROOT / "stress"
    programs = sorted((stress / "stacks").glob("*.finch"))
    if not programs:
        raise RuntimeError("No Finch stack tests found")
    programs.extend(stress / f"{case}.finch" for case in OWNERSHIP_CASES)
    if len({p.stem for p in programs}) != len(programs):
        raise RuntimeError("Duplicate native workload name would overwrite the evidence")
    for source in programs:
        if not source.is_file():
            raise RuntimeError(f"Missing native workload {source}")
    return programs


def native_tests(args, env, link, logs, work):
    for source in native_programs():
        binary = work / source.stem
        command(logs / f"{source.stem}-build.log", [
            args.finchc, "build", source, "--release",
            "--runtime-lib", link["FINCH_RT_LIB"], "-o", binary,
        ], link)
        for mode, options in [("default", []), ("heavy", ["--heavy"])]:
            log = logs / f"{source.stem}-{mode}.log"
            _, text = command(log, [binary, *options], env)
            if not text.startswith(f"ok {source.stem} ") or len(text.splitlines()) != 1:
                raise RuntimeError(f"Invalid workload summary in {log}")
            print(text.strip())


def profile_tests(args, host, env, link, logs):
    # The callback crate locates finch-runtime using a relative path. Keep
    # the package at the same depth and never reuse an ordinary Finch build.
    with tempfile.TemporaryDirectory(prefix=".sanitizer-", dir=PROFILE.parent) as temp:
        fixture = Path(temp)
        for part in ("src", "callbacks/src"):
            shutil.copytree(PROFILE / part, fixture / part)
        for part in ("finch.toml", "callbacks/Cargo.toml"):
            shutil.copy2(PROFILE / part, fixture / part)
        tools = fixture / "bin"
        tools.mkdir()
        shutil.copy2(SUPPORT / "shim-cargo", tools / "cargo")
        shim = dict(link, FINCH_HOST=host, FINCH_CARGO=shutil.which("cargo", path=env["PATH"]),
                    PATH=f"{tools}{os.pathsep}{env['PATH']}")
        # Build in dev, matching finch-rt and the instrumented Rust std.
        command(logs / "profile-build.log", [
            args.finch, "build", "--manifest-path", fixture / "finch.toml",
            "--runtime-lib", link["FINCH_RT_LIB"],
        ], shim, 1200)
        run = [sys.executable, "-I", ROOT / "scripts/profile-runtime.py", "--no-trace",
               "--executable", fixture / "target/debug/runtime_profile"]
        for suite, options in [("ordinary", []), ("bursts", ["--suite", "bursts"])]:
            log = logs / f"profile-{suite}.log"
            _, text = command(log, [*run, *options], env, 3000)
            modes = re.findall(r"^Checking (\S+)$", text, re.M)
            summary = f"Passed {len(modes)} workloads × 1 run(s)."
            if len(set(modes)) < 2 or modes[0] != "idle" or not text.rstrip().endswith(summary):
                raise RuntimeError(f"Incomplete profile in {log}")
            print(summary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sanitizer", required=True, choices=["address", "thread"])
    parser.add_argument("--target-dir", type=Path, help="Cargo output and evidence directory")
    parser.add_argument("--epoll", action="store_true", help="disable Linux rings at compile time")
    parser.add_argument("--compiler", action="store_true", help="include all compiler library tests")
    parser.add_argument("--toolchain", default="nightly-2026-08-21", help="Rust nightly with rust-src")
    parser.add_argument("--finch", type=Path, default=ROOT / "target/release/finch")
    parser.add_argument("--finchc", type=Path, default=ROOT / "target/release/finchc")
    args = parser.parse_args()
    if args.epoll and sys.platform != "linux":
        parser.error("--epoll requires Linux")
    for program in [args.finch, args.finchc]:
        if not program.is_file() or not os.access(program, os.X_OK):
            parser.error(f"Build the checkout tools or provide an executable path for {program}")
    args.finch, args.finchc = args.finch.resolve(), args.finchc.resolve()
    with macos_run():
        run_sanitizer(args)


def run_sanitizer(args):
    name = args.sanitizer + ("-epoll" if args.epoll else "")
    target = (args.target_dir or ROOT / "target/sanitizers" / name).resolve()
    target.mkdir(parents=True, exist_ok=True)
    logs = Path(tempfile.mkdtemp(prefix=f"{name}-logs-", dir=target))
    print(f"Evidence in {logs}", flush=True)
    resource.setrlimit(resource.RLIMIT_CORE, (0, resource.getrlimit(resource.RLIMIT_CORE)[1]))
    env = dict(
        os.environ, RUSTUP_TOOLCHAIN=args.toolchain, CARGO_TARGET_DIR=str(target),
        CARGO_INCREMENTAL="0", CARGO_PROFILE_DEV_OPT_LEVEL="1", CARGO_PROFILE_TEST_OPT_LEVEL="1",
        CARGO_PROFILE_DEV_DEBUG="1", CARGO_PROFILE_TEST_DEBUG="1", RUST_BACKTRACE="1",
        RUSTFLAGS=f"-Zsanitizer={args.sanitizer} -Cforce-frame-pointers=yes",
        ASAN_OPTIONS="halt_on_error=1:abort_on_error=0:detect_leaks=1:detect_stack_use_after_return=1:"
                     "min_uar_stack_size_log=16:max_uar_stack_size_log=16",
        TSAN_OPTIONS="halt_on_error=1", LSAN_OPTIONS="exitcode=23",
    )
    env.pop("CARGO_ENCODED_RUSTFLAGS", None)
    env.setdefault("CARGO_BUILD_JOBS", "3")
    _, version = command(logs / "rustc.log", ["rustc", "-vV"], env, 120)
    host = next(line[6:] for line in version.splitlines() if line.startswith("host: "))
    _, libdir = command(logs / "libdir.log", ["rustc", "--print", "target-libdir"], env, 120)
    flags = ["--locked", "--target", host, "-Zbuild-std"]
    runtime_flags = flags + (["--features", "finch-rt/test-epoll"] if args.epoll else [])
    command(logs / "archive.log", ["cargo", "build", *runtime_flags, "-p", "finch-rt"], env, 3600)
    archive = (target / host / "debug/libfinch_rt.a").resolve(strict=True)
    # Only Finch links use compiler-rt explicitly. Cargo must use its own CC.
    link = dict(env, FINCH_RT_LIB=str(archive), FINCH_SANITIZER=args.sanitizer,
                FINCH_RUST_LIBDIR=libdir.strip(), CC=str(SUPPORT / "cc"))
    triple = host.replace("-", "_")
    for key in [f"CC_{host}", f"CC_{triple}", f"CARGO_TARGET_{triple.upper()}_LINKER"]:
        link.pop(key, None)
    with tempfile.TemporaryDirectory(prefix="fixtures-", dir=target) as temp:
        work = Path(temp)
        finding = rust_tests(args, flags, runtime_flags, env, link, logs, work)
        native_tests(args, env, link, logs, work)
        profile_tests(args, host, env, link, logs)
    result = "with a matching macOS libcurl finding" if finding else "without sanitizer findings"
    print(f"{name} checks finished {result}. Evidence in {logs}.")


if __name__ == "__main__":
    try:
        main()
    except (RuntimeError, OSError, subprocess.TimeoutExpired) as error:
        sys.exit(str(error))
