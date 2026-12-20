#!/usr/bin/env bash
# Exercise the shipped tools in a clean native environment, without Cargo.
set -euo pipefail

if [[ $# != 1 || ${1:-} == --help ]]; then
    echo "Usage: $0 path/to/finch-PLATFORM.tar.gz" >&2
    [[ ${1:-} == --help ]] && exit 0
    exit 2
fi

repo=$(cd "$(dirname "$0")/.." && pwd -P)
python3 -I - "$repo" "$1" <<'PY'
from pathlib import Path
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile


def require(condition, message):
    if not condition:
        raise SystemExit(message)


examples = Path(sys.argv[1]) / "examples"
archive = Path(sys.argv[2]).absolute()
host = os.uname()
targets = {
    ("Darwin", "arm64"): ("finch-macos-arm64", "Mach-O", "arm64"),
    ("Linux", "aarch64"): ("finch-linux-arm64", "ELF", "aarch64"),
    ("Linux", "arm64"): ("finch-linux-arm64", "ELF", "aarch64"),
    ("Linux", "x86_64"): ("finch-linux-x64", "ELF", "x86-64"),
}
target = targets.get((host.sysname, host.machine))
require(target, f"Unsupported host: {host.sysname} {host.machine}")
name, binary_format, architecture = target
require(archive.name == f"{name}.tar.gz", f"Expected {name}.tar.gz for this host")


def unpack(destination):
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    sidecar = Path(f"{archive}.sha256").read_text(encoding="ascii")
    require(sidecar.strip() == f"{digest}  {archive.name}", f"Checksum mismatch: {archive}")

    # Verify the exact layout before extraction, including permissions. No
    # links, duplicate paths, build directories or unexpected metadata files.
    directories = {name, f"{name}/bin", f"{name}/lib"}
    tools = {f"{name}/bin/{tool}" for tool in ("finch", "finchc", "finch-lsp")}
    files = {f"{name}/LICENSE", f"{name}/README.txt", f"{name}/lib/libfinch_rt.a"}
    expected = directories | tools | files
    with tarfile.open(archive, "r:gz") as bundle:
        for member in bundle:
            path = member.name
            require(path in expected, f"Unexpected or duplicate archive entry: {path}")
            expected.remove(path)
            if path in directories:
                require(member.isdir(), f"Expected directory: {path}")
            else:
                require(member.isfile() and member.size > 0, f"Expected regular file: {path}")
            mode = 0o644 if path in files else 0o755
            require(member.mode == mode, f"Unexpected permissions on {path}: {oct(member.mode)}")
    require(not expected, f"Missing archive entries: {sorted(expected)}")
    subprocess.run(["tar", "-xzf", archive], cwd=destination, env=env, check=True)
    return destination / name


def check_arch(path):
    description = subprocess.check_output(["file", "-b", path], env=env, text=True)
    require(binary_format in description and architecture in description,
            f"Expected {binary_format} {architecture}, got {path}: {description}")


def run(*args, data=b"", expect_error=None):
    print("+", *args, flush=True)
    result = subprocess.run(args, cwd=work, env=env, input=data, capture_output=True, timeout=90)
    error = result.stderr.decode(errors="replace")
    if expect_error:
        require(result.returncode == 1 and expect_error in error,
                f"Expected a diagnostic containing {expect_error!r}, got {result!r}")
    else:
        require(result.returncode == 0, f"Exit {result.returncode}: {error}\n{result.stdout!r}")
    return result.stdout


def check_lsp():
    def frame(**message):
        body = json.dumps({"jsonrpc": "2.0", **message}).encode()
        return f"Content-Length: {len(body)}\r\n\r\n".encode() + body

    requests = b"".join([
        frame(id=1, method="initialize", params={"capabilities": {}}),
        frame(method="initialized", params={}),
        frame(id=2, method="shutdown", params=None),
        frame(method="exit", params=None),
    ])
    output = run(prefix / "bin/finch-lsp", "--stdio", data=requests)
    responses = {}
    while output:
        header, body = output.split(b"\r\n\r\n", 1)
        size = int(header.split(b":", 1)[1])
        message = json.loads(body[:size])
        responses[message.get("id")] = message
        output = body[size:]
    initialized = responses.get(1, {}).get("result") or {}
    require(initialized.get("serverInfo", {}).get("name") == "finch-lsp",
            f"LSP initialization failed: {responses}")
    require(initialized.get("capabilities", {}).get("codeActionProvider"),
            "The language server did not advertise quick fixes")
    require(responses.get(2, {}).get("result", False) is None, f"LSP shutdown failed: {responses}")


def check_drivers():
    run(finch, "new", "hello")
    shutil.copyfile(examples / "hello_42.finch", work / "hello/src/main.finch")
    standalone = [finchc, "run", "hello_42.finch", "--no-cache"]
    package = [finch, "run", "--manifest-path", "hello/finch.toml"]

    # Both commands must need this exact library. Try without it before any
    # successful build can populate the project's caches.
    runtime = prefix / "lib/libfinch_rt.a"
    hidden = runtime.rename(prefix / "lib/hidden.a")
    for command in (standalone, package):
        run(*command, expect_error="could not locate Finch runtime")
    hidden.rename(runtime)
    for command in (standalone, package):
        for profile in ([], ["--release"]):
            output = run(*command, *profile)
            require(output.splitlines() == [b"42"], f"Expected 42, got {output!r}")


def check_editor_tools():
    code = "func main(){\nvar count=42\nprint(count)\n}\n"
    source = work / "editor.finch"
    source.write_text(code)
    run(finch, "fmt", source)
    run(finch, "fmt", "--check", source)
    formatted = source.read_text()
    require("var count = 42" in formatted, "Formatter did not normalize spacing")
    run(finch, "lint", "--dry-run", source)
    require(source.read_text() == formatted, "A preview changed the source file")
    run(finch, "lint", "--fix", "--deny-warnings", source)
    require(source.read_text() == formatted.replace("var count", "let count"), "Wrong lint edit")
    run(finchc, "lint", "--deny-warnings", source)

    source.write_text("func find(_ n: Int, _ ok: Bool) -> (Int, Bool) { (n, ok) }\n")
    run(finch, "lint", "--deny-warnings", source)
    run(finch, "lint", "--extended", "--deny-warnings", source, expect_error="L0027")
    source.write_text("enum Chain { case item(Chain) }\n")
    run(finchc, "check", source, expect_error="E0374")


def check_example(source, expected):
    for profile in ([], ["--release"]):
        output = run(finchc, "run", source + ".finch", "--no-cache", *profile).decode()
        require(output.splitlines() == expected, f"Unexpected output from {source}:\n{output}")


# Ignore TMPDIR, which CI can set to a path inside a source checkout. A clean
# home, absolute tool paths and only system linker tools on PATH keep installed
# Finch binaries, FINCH_RT_LIB and local caches out of these checks.
with tempfile.TemporaryDirectory(dir="/tmp", prefix="Finch package ") as scratch:
    work = Path(scratch).resolve()
    env = {"HOME": str(work), "PATH": "/usr/bin:/bin", "TMPDIR": str(work)}
    prefix = unpack(work)
    finch = prefix / "bin/finch"
    finchc = prefix / "bin/finchc"
    version = os.environ.get("FINCH_RELEASE_VERSION")
    for tool in (finch, finchc, prefix / "bin/finch-lsp"):
        check_arch(tool)
        banner = run(tool, "--version").decode().strip()
        if not version:
            version = banner.removeprefix(tool.name + " ")
        require(version and banner == f"{tool.name} {version}", f"Unexpected tool version: {banner}")
    for source in ("hello_42", "actor_and_locks", "greenthread_fanout", "tcp_ping_pong", "regex_builder"):
        shutil.copyfile(examples / f"{source}.finch", work / f"{source}.finch")

    check_lsp()
    check_drivers()
    check_editor_tools()
    check_example("regex_builder", [
        "finch-macos-arm64.tar.gz -> macos-arm64",
        "finch-linux-arm64.tar.gz -> linux-arm64",
        "finch-linux-x64.tar.gz -> linux-x64",
        "finch-macos-x64.tar.gz -> skip",
        "finch-linux-x64.tar.gz.sha256 -> skip",
    ])
    check_example("actor_and_locks", [
        "actor: saved=Ada removed=true current=nil",
        "atomic: before=10 after=14 batch0=14 batch1=18 final=22",
        "mutex: initial=10 prev=10 afterUpdate=11 drained=11 final=0",
        "withLocks2: first=moved second=empty src=0 dst=5",
        "withLocks3: move=moved empty=empty src=1 dst=4 log=Moved one item",
    ])
    check_example("greenthread_fanout", [
        "greenthreads_total=250",
        "histogram=shard-0=30,shard-1=30,shard-2=30,shard-3=30",
        "grouped_sum=7140",
        "set_common=café,shared",
        "set_union_count=8",
        "set_only0=only-0",
        "parmap_count=96 region0=32 high_scores=23 total_score=634",
        "utf8_nfc_ok=true sample_high=10,10,10,10,10",
        "vaults=A:68,B:132,C:132,D:68 total=400 ops=32",
    ])
    (work / "finch_io_demo.tmp").write_text("line-one\nline-two\n", encoding="ascii")
    check_example("tcp_ping_pong", [
        "port_ok=true",
        "ping_byte=42",
        "client_read=pong:ping",
        "server_read=hello finch",
        "reader_independent=true",
        "file_shared_alias=true",
        "reader_bytes_ok=true",
    ])

print(f"Verified {archive.name}")
PY
