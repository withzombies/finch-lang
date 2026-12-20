#!/usr/bin/env bash
# Compare ELF symbol bodies with the byte slices decoded by the Rust proofs.
# Accept GNU binutils or LLVM equivalents. Only --self-test needs a compiler.
set -euo pipefail
if [[ $# != 1 ]]; then
    echo "usage: $0 <ELF-or-static-archive> | --self-test" >&2
    exit 2
fi
root="$(cd "$(dirname "$0")/.." && pwd)"
export LC_ALL=C
exec python3 - "$root/crates/finch-rt/src/sched/asm_verify_x86_64/bytes.rs" "$1" <<'PY'
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile

def tool(name):
    override = os.environ.get(name.upper())
    if override:
        return override
    if sys.platform == "darwin" and shutil.which("llvm-" + name):
        return "llvm-" + name
    return name

def run(*args, source=None):
    return subprocess.check_output(args, input=source, text=True, stderr=subprocess.PIPE)

def proof_bytes(path):
    source = path.read_text()
    result = {}
    for name in ("CONTEXT_SWITCH", "TASK_TRAMPOLINE", "CALL_ON_STACK"):
        pattern = rf"\bconst\s+{name}\s*:\s*&\[u8\]\s*=\s*&\[(.*?)\]\s*;"
        bodies = re.findall(pattern, source, re.S)
        if len(bodies) != 1 or not re.fullmatch(r"\s*(?:0x[\da-fA-F]{2},\s*)+", bodies[0]):
            sys.exit(f"expected one nonempty hex byte slice for {name} in {path}")
        result["finch_" + name.lower()] = bytes(int(s, 16) for s in bodies[0].split(",")[:-1])
    return result

def verify(path, expected):
    formats = re.findall(r"file format\s+(\S+)", run(tool("objdump"), "-f", path))
    if not formats or set(formats) != {"elf64-x86-64"}:
        raise ValueError("expected x86-64 ELF, found " + ", ".join(sorted(set(formats))))
    index = run(tool("nm"), "-g", "-S", "-P", "--defined-only", path)
    symbols = [line.split() for line in index.splitlines() if line.startswith("finch_")]
    for name, body in expected.items():
        entries = [row for row in symbols if row[0] == name]
        if len(entries) != 1 or len(entries[0]) != 4 or entries[0][1] != "T":
            raise ValueError(f"{name}: expected exactly one sized global text symbol")
        start, size = (int(n, 16) for n in entries[0][2:])
        if size != len(body):
            raise ValueError(f"{name}: symbol size {size}, expected {len(body)} bytes")

        # Bound the dump by st_size. LLVM can print padding NOPs up to the
        # next label even when they are outside the actual function.
        dump = run(tool("objdump"), "-d", "-j", ".text", f"--start-address={start:#x}",
                   f"--stop-address={start + size:#x}", path).splitlines()
        labels = [i for i, line in enumerate(dump) if line.endswith(f" <{name}>:")]
        if len(labels) != 1 or int(dump[labels[0]].split()[0], 16) != start:
            raise ValueError(f"{name}: expected one disassembly at {start:#x}")
        actual = bytearray()
        for line in dump[labels[0] + 1:]:
            match = re.match(r"^\s*([\da-fA-F]+):\s+((?:[\da-fA-F]{2}\s+)+)", line)
            if not match:
                break
            if int(match[1], 16) != start + len(actual):
                raise ValueError(f"{name}: noncontiguous dump at byte {len(actual)}")
            actual.extend(bytes.fromhex(match[2]))
        if len(actual) != size:
            raise ValueError(f"{name}: disassembled {len(actual)} of {size} symbol bytes")
        for offset, (got, wanted) in enumerate(zip(actual, body)):
            if got != wanted:
                raise ValueError(f"{name}+{offset:#x}: byte {got:#04x}, expected {wanted:#04x}")

def self_test(expected):
    # Test real tools on assembled fixtures. A positive control prevents a
    # missing tool from masquerading as a successful rejection.
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / "test.o"
        cc = [os.environ.get("CC", "cc")]
        if sys.platform == "darwin":
            cc += ["-target", "x86_64-unknown-linux-gnu"]
        for case, diagnostic in [
            ("valid", None),
            ("changed byte", "finch_context_switch+0x0: byte"),
            ("truncated", "finch_task_trampoline: symbol size"),
            ("extra instruction", "finch_call_on_stack: symbol size"),
            ("missing", "finch_context_switch: expected exactly one"),
            ("wrong machine", "expected x86-64 ELF"),
        ]:
            parts = expected.copy()
            if case == "changed byte":
                parts["finch_context_switch"] = b"\x90" + parts["finch_context_switch"][1:]
            elif case == "truncated":
                parts["finch_task_trampoline"] = parts["finch_task_trampoline"][:-1]
            elif case == "extra instruction":
                parts["finch_call_on_stack"] += b"\x90"
            elif case == "missing":
                del parts["finch_context_switch"]
            source = ".text\n"
            for name, data in parts.items():
                source += f".globl {name}\n.type {name}, @function\n{name}:\n"
                source += ".byte " + ",".join(map(str, data)) + f"\n.size {name}, .-{name}\n"
            run(*cc, "-x", "assembler", "-c", "-", "-o", path, source=source)
            if case == "wrong machine":
                # ELF e_machine = EM_AARCH64. Keep all names and bytes intact.
                with path.open("r+b") as obj:
                    obj.seek(18)
                    obj.write(b"\xb7\x00")
            try:
                verify(path, expected)
            except ValueError as err:
                if diagnostic is None or diagnostic not in str(err):
                    raise
                print(f"rejected {case}: {err}")
            else:
                if diagnostic:
                    sys.exit(f"gate unexpectedly accepted {case}")

try:
    expected = proof_bytes(Path(sys.argv[1]))
    if sys.argv[2] == "--self-test":
        self_test(expected)
    else:
        verify(Path(sys.argv[2]).resolve(), expected)
        print("verified x86-64 ELF: " + ", ".join(f"{k} ({len(v)} bytes)" for k, v in expected.items()))
except subprocess.CalledProcessError as err:
    sys.exit(f"{err}\n{err.stderr.strip()}")
except (OSError, ValueError) as err:
    sys.exit(f"x86-64 assembly check failed: {err}")
PY
