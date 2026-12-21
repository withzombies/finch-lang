"""Send one prebuilt fixture and its trace scripts to a trusted SSH host."""

import hashlib
import json
from pathlib import Path
import shlex
import subprocess
import tarfile
import tempfile

SCRIPTS = Path(__file__).resolve().parent.parent


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1 << 20), b""):
            checksum.update(block)
    return checksum.hexdigest()


def options(args):
    flags = ["--executable", "./runtime_profile"]
    if args.no_trace:
        flags.extend(["--no-trace", "--repeat", str(args.repeat)])
    else:
        flags.extend(["--json", "result.json"])
    for flag in ("kernel", "from_exec", "sudo", "check", "stack_check", "timer_race"):
        if getattr(args, flag):
            flags.append("--" + flag.replace("_", "-"))
    for key in ("suite", "epoll", "expect_backend"):
        if getattr(args, key):
            flags.extend(["--" + key.replace("_", "-"), getattr(args, key)])
    for case in args.case or ():
        flags.extend(["--case", case])
    return flags


def run(args):
    executable = args.executable.resolve(strict=True)
    # Keep the one connection open through cleanup. Only report JSON
    # travels on stdout. A failed check still leaves the counts to inspect.
    shell = """
set -eu
umask 077
work=$(mktemp -d "$HOME/.finch-trace.XXXXXXXX")
trap 'rm -rf "$work"' EXIT
cd "$work"
tar -xzf -
status=0
python3 -I profile-runtime.py %s >&2 || status=$?
if test -s result.json; then cat result.json; fi
exit "$status"
""" % shlex.join(options(args))
    with tempfile.TemporaryFile() as upload:
        with tarfile.open(fileobj=upload, mode="w:gz", dereference=True, compresslevel=1) as archive:
            archive.add(executable, "runtime_profile", recursive=False)
            archive.add(SCRIPTS / "profile-runtime.py", "profile-runtime.py")
            for file in sorted((SCRIPTS / "runtime_traces").iterdir()):
                if file.is_file() and file.suffix in (".py", ".d"):
                    archive.add(file, "runtime_traces/" + file.name)
        upload.seek(0)
        result = subprocess.run(
            ["ssh", "-S", "none", "-o", "BatchMode=yes", "-o", "ConnectionAttempts=3",
             "-o", "ConnectTimeout=15", "-o", "ServerAliveInterval=15", "-o", "ServerAliveCountMax=3",
             "--", args.ssh, "sh -c " + shlex.quote(shell)],
            stdin=upload, stdout=subprocess.PIPE,
        )
    if result.stdout:
        data = json.loads(result.stdout)
        if data["executable_sha256"] != digest(executable):
            raise RuntimeError("the tested executable differs from the local fixture")
        if args.json:
            args.json.write_bytes(result.stdout)
    if result.returncode:
        raise RuntimeError(f"remote trace exited with status {result.returncode}")
    if not args.no_trace and not result.stdout:
        raise RuntimeError("missing remote trace report")
