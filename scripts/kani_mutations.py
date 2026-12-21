#!/usr/bin/env python3
"""Check a curated set of implementation faults against the real Kani gate.

Run selected proofs on clean source, inject one known mistake at a time in
a disposable copy, then rerun the same proofs after restoring the original.
A timeout, a different assertion or an incomplete result is inconclusive.
"""

import argparse
from dataclasses import dataclass
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_results import CHECKS, HARNESS, REQUIRED, check_harness, validate
from runtime_traces.host_lock import macos_run

ROOT = Path(__file__).resolve().parents[1]
CATALOG = Path(__file__).with_suffix(".json")
FAILED = "Complete - 0 successfully verified harnesses, 1 failures, 1 total."


@dataclass(frozen=True)
class Mutation:
    id: str
    path: str
    before: str
    after: str
    harness: str
    expect: str

    @property
    def package(self):
        # The runtime consumes the collection operation records declared by
        # finch-abi. Its allocation proofs exercise the shared implementation.
        crate = self.path.split("/")[1]
        return "finch-rt" if crate == "finch-abi" else crate

    def apply(self, original):
        if not self.before or original.count(self.before) != 1 or self.before == self.after:
            raise ValueError(f"{self.id} needs one unambiguous source change")
        return original.replace(self.before, self.after)


def cases():
    entries = [Mutation(**row) for row in json.loads(CATALOG.read_text())]
    seen = set()
    for case in entries:
        if case.id in seen or not re.fullmatch(r"[a-z0-9-]+", case.id):
            raise ValueError(f"invalid or duplicate case {case.id}")
        seen.add(case.id)
        path = Path(case.path)
        if (not re.fullmatch(r"crates/finch-(abi|rt|sema|mir|codegen|runtime|bindgen)/src/[\w/]+\.rs", case.path)
                or "kani_proofs" in path.with_suffix("").parts):
            raise ValueError(f"{case.id} must change a production source file")
        case.apply((ROOT / path).read_text())
        if not case.expect or minimum(case.harness) == 0:
            raise ValueError(f"{case.id} needs a named failure and a required cover goal")
    if not entries:
        raise ValueError("empty Kani mutation catalog")
    return entries


def minimum(harness):
    return max(group.get(harness, 0) for group in REQUIRED.values())


def clean_result(output, expected):
    # A subset still owes every cover goal required of these harnesses.
    counts = validate(output, "mutation", expected)
    parts = HARNESS.split(output)
    for name, text in zip(parts[1::2], parts[2::2]):
        check_harness(name, text, minimum(name))
    return counts


def classify(case, code, output):
    if code == 0:
        clean_result(output, [case.harness])
        return "survived"
    parts = HARNESS.split(output)
    if code != 1 or len(parts) != 3 or parts[1] != case.harness:
        raise ValueError("missing or unexpected failing harness")
    body = parts[2]
    checks = [m for line in body.splitlines() if (m := CHECKS.fullmatch(line))]
    messages = re.findall(r"^Failed Checks: (.+)$", body, re.MULTILINE)
    summary = f"Verification failed for - {case.harness}\n{FAILED}"
    if (len(checks) != 1 or not messages or body.count("VERIFICATION RESULT:") != 1
            or re.findall(r"^VERIFICATION:- .+$", output, re.MULTILINE) != ["VERIFICATION:- FAILED"]
            or re.findall(r"^Complete - .+$", output, re.MULTILINE) != [FAILED]
            or not body.rstrip().endswith(summary)
            or any("unwinding assertion" in message for message in messages)):
        raise ValueError("incomplete proof, timeout or solver failure")
    failed, total, unreachable = (int(value or 0) for value in checks[0].groups())
    if failed != len(messages) or failed > total - unreachable:
        raise ValueError("inconsistent failure counts")
    if case.expect not in [msg.strip('"') for msg in messages]:
        raise ValueError(f"wrong failure {messages}")
    return "caught"


def prove(work, package, names, log, timeout):
    args = ["cargo", "kani", "-p", package, "--output-format", "terse", "--exact",
            "-Z", "unstable-options", "--harness-timeout", str(timeout)]
    if package == "finch-rt":
        args += ["--no-default-features", "-Z", "stubbing"]
    for name in names:
        args += ["--harness", name]
    env = dict(os.environ, CARGO_TARGET_DIR=str(work / "target"), CARGO_INCREMENTAL="0",
               CARGO_PROFILE_DEV_STRIP="none")
    with log.open("x") as out:
        result = subprocess.run(args, cwd=work, env=env, stdout=out, stderr=subprocess.STDOUT)
    return result.returncode, log.read_text()


def run(work, selected, out, timeout):
    # Never edit or compile against the caller's working tree or target.
    for file in ("Cargo.lock", "Cargo.toml", "clippy.toml"):
        shutil.copyfile(ROOT / file, work / file)
    for folder in ("crates", "stdlib"):
        shutil.copytree(ROOT / folder, work / folder, ignore=shutil.ignore_patterns("target"))
    records = []
    controls = []
    for package in sorted({case.package for case in selected}):
        group = [case for case in selected if case.package == package]
        names = sorted({case.harness for case in group})

        def control(phase):
            log = out / f"{package}-{phase}.log"
            code, text = prove(work, package, names, log, timeout)
            if code:
                raise ValueError(f"{phase} failed, see {log}")
            count, covers = clean_result(text, names)
            controls.append(dict(package=package, phase=phase, proofs=names, covers=covers))
            print(f"{package} {phase} — {count} proofs, {covers} covers", flush=True)

        control("baseline")
        for case in group:
            path = work / case.path
            original = path.read_text()
            log = out / f"{case.id}.log"
            started = time.monotonic()
            changed = case.apply(original)
            path.write_text(changed)
            try:
                code, text = prove(work, package, [case.harness], log, timeout)
            finally:
                path.write_text(original)
            try:
                result = classify(case, code, text)
            except ValueError as error:
                result = "inconclusive"
                print(f"{case.id} — {error}", flush=True)
            elapsed = round(time.monotonic() - started, 2)
            print(f"{result} {case.id} ({elapsed}s)", flush=True)
            records.append(dict(id=case.id, harness=case.harness, result=result, seconds=elapsed,
                                path=case.path, expected=case.expect, exit_code=code,
                                original_sha256=hashlib.sha256(original.encode()).hexdigest(),
                                mutant_sha256=hashlib.sha256(changed.encode()).hexdigest()))
            (out / "results.json").write_text(json.dumps(records, indent=2) + "\n")
        control("restored")
    count = sum(row["result"] == "caught" for row in records)
    # Only write the final report after the last restored control passes.
    report = dict(caught=count, total=len(selected), controls=controls,
                  catalog_sha256=hashlib.sha256(CATALOG.read_bytes()).hexdigest())
    (out / "summary.json").write_text(json.dumps(report, indent=2) + "\n")
    print(f"{count} of {len(selected)} mutations caught and clean controls passed")
    return count == len(selected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--case", action="append", help="run only this case (repeatable)")
    parser.add_argument("--list", action="store_true", help="validate the catalog without running Kani")
    parser.add_argument("--output", type=Path, help="new directory for logs and results")
    parser.add_argument("--timeout", type=int, default=300, help="seconds per harness")
    args = parser.parse_args()
    selected = cases()
    if args.case:
        selected = [c for c in selected if c.id in args.case]
        if not selected or len(selected) != len(args.case):
            parser.error("unknown or repeated mutation name")
    if args.list:
        for case in selected:
            print(case.id, case.harness)
        return True
    if args.timeout < 1:
        parser.error("--timeout must be positive")
    if args.output:
        out = args.output.resolve()
        out.mkdir(parents=True)
    else:
        target = ROOT / "target"
        target.mkdir(exist_ok=True)
        out = Path(tempfile.mkdtemp(prefix="kani-mutations-", dir=target))
    print(f"Evidence in {out}", flush=True)
    with macos_run(), tempfile.TemporaryDirectory(prefix="finch-mutants-") as scratch:
        return run(Path(scratch), selected, out, args.timeout)


if __name__ == "__main__":
    try:
        sys.exit(0 if main() else 1)
    except (ValueError, OSError) as error:
        sys.exit(f"Kani mutation check failed — {error}")
