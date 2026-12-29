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
import platform
import re
import shutil
import subprocess
import sys
import tempfile
import time

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_results import CHECKS, HARNESS, REQUIRED, check_harness, require_summary, result_rows, validate
from runtime_traces.host_lock import macos_run

ROOT = Path(__file__).resolve().parents[1]
CATALOG = Path(__file__).with_suffix(".json")
INVENTORY = CATALOG.with_suffix(".required.json")
FAILED = "Complete - 0 successfully verified harnesses, 1 failures, 1 total."


@dataclass(frozen=True)
class Mutation:
    id: str
    path: str
    before: str
    after: str
    harness: str
    expect: str
    related: tuple = ()

    @property
    def package(self):
        # The runtime consumes the collection operation records declared by
        # finch-abi. Its allocation proofs exercise the shared implementation.
        crate = self.path.split("/")[1]
        if crate == "finch-abi" and self.harness.startswith("kani_proofs::collections::"):
            return "finch-rt"
        return crate

    def apply(self, original):
        if not self.before or original.count(self.before) != 1 or self.before == self.after:
            raise ValueError(f"{self.id} needs one unambiguous source change")
        return original.replace(self.before, self.after)


def production_source(path):
    # Keep the target inside a workspace source tree. Proof and test modules
    # are observations of a fault, never candidates for the injected edit.
    if not re.fullmatch(r"crates/(finchc|finch-[a-z]+)/src/(?:\w+/)*\w+\.rs", path):
        return False
    source = Path(path)
    if any(part in {"kani_proofs", "contracts", "tests", "test", "benches"}
           or part.endswith("_tests") for part in source.with_suffix("").parts[3:]):
        return False
    return (ROOT / source.parts[0] / source.parts[1] / "Cargo.toml").is_file()


def cases():
    entries = [Mutation(**row) for row in json.loads(CATALOG.read_text())]
    seen = {}
    edits = {}
    for case in entries:
        if case.id in seen or not re.fullmatch(r"[a-z0-9-]+", case.id):
            raise ValueError(f"invalid or duplicate case {case.id}")
        seen[case.id] = case.harness
        path = Path(case.path)
        if not production_source(case.path):
            raise ValueError(f"{case.id} must change a production source file")
        changed = case.apply((ROOT / path).read_text())
        edit = (case.path, hashlib.sha256(changed.encode()).digest())
        if edit in edits:
            raise ValueError(f"{case.id} duplicates the change in {edits[edit]}")
        edits[edit] = case.id
        if not case.expect or minimum(case.harness) == 0:
            raise ValueError(f"{case.id} needs a named failure and a required cover goal")
    # Validate before applying --case. A truncated catalog must not define
    # its own success criterion, even when every remaining mutant fails.
    required = json.loads(INVENTORY.read_text())
    if not required or not isinstance(required, dict):
        raise ValueError("missing required mutation inventory")
    for harness, names in required.items():
        if not isinstance(names, list) or not names or len(set(names)) != len(names):
            raise ValueError(f"invalid required mutation list for {harness}")
        for name in names:
            if seen.get(name) != harness:
                raise ValueError(f"required mutation {name} must exercise {harness}")
    return entries


def part(entries, spec):
    """Take one share of the cases, such as 2/3. The cases of a proof stay together."""
    match = re.fullmatch(r"([1-9]\d*)/([1-9]\d*)", spec)
    number, count = map(int, match.groups()) if match else (0, 0)
    harnesses = sorted({case.harness for case in entries})
    if not 1 <= number <= count <= len(harnesses):
        raise ValueError(f"invalid part {spec}, expected a value such as 1/3")
    chosen = set(harnesses[number - 1::count])
    return [case for case in entries if case.harness in chosen]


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
    rows = result_rows(case.harness, body, "FAILED")
    checks = CHECKS.fullmatch(rows[0])
    messages = re.findall(r"^Failed Checks: (.*?)(?=^ File:|^Failed Checks:|^VERIFICATION:-|\Z)",
                          body, re.MULTILINE | re.DOTALL)
    messages = [" ".join(msg.strip().strip('"').split()) for msg in messages]
    summary = f"Verification failed for - {case.harness}\n{FAILED}"
    require_summary(output, summary)
    if not messages or any("unwinding assertion" in message for message in messages):
        raise ValueError("incomplete proof, timeout or solver failure")
    failed, total, unreachable = (int(value or 0) for value in checks.groups())
    if failed != len(messages) or failed > total - unreachable:
        raise ValueError("inconsistent failure counts")
    if case.expect not in messages or set(messages) - {case.expect, *case.related}:
        raise ValueError(f"wrong failure {messages}")
    return "caught"


def prove(work, package, names, log, timeout, *, output="terse", peaks=None):
    args = ["cargo", "kani", "-p", package, "--lib", "--output-format", output, "--exact",
            "-Z", "unstable-options", "--harness-timeout", str(timeout),
            "-Z", "stubbing", "-Z", "function-contracts", "-Z", "mem-predicates"]
    if package == "finch-rt":
        args += ["--no-default-features"]
    for name in names:
        args += ["--harness", name]
    env = dict(os.environ, CARGO_TARGET_DIR=str(work / "target"),
               CARGO_BUILD_BUILD_DIR=str(work / "target"), CARGO_INCREMENTAL="0",
               CARGO_PROFILE_DEV_STRIP="none")
    with log.open("x", encoding="utf-8") as out:
        print(f"Host {platform.system()} {platform.machine()}", file=out)
        if os.environ.get("GITHUB_SHA"):
            print("Revision", os.environ["GITHUB_SHA"], file=out)
        print("Command", *args, file=out, flush=True)
        # A changed proof can need far more memory than the proof itself.
        watched = [sys.executable, "-I", str(Path(__file__).with_name("kani_memory.py"))]
        if peaks is not None:
            watched += ["--peaks", str(peaks)]
        watched += ["--", *args]
        result = subprocess.run(watched, cwd=work, env=env, stdout=out, stderr=subprocess.STDOUT)
    return result.returncode


def read_log(path, hashes, expected=None):
    """Check the bytes we actually parse, including run-specific diagnostics."""
    data = path.read_bytes()
    digest = hashlib.sha256(data).hexdigest()
    if expected is not None and digest != expected.get(path.name):
        raise ValueError(f"{path.name} log digest differs from the saved run")
    hashes[path.name] = digest
    return data.decode("utf-8")


COPY_FILES = ("Cargo.lock", "Cargo.toml", "clippy.toml")
COPY_DIRS = ("crates", "stdlib")
IGNORE = shutil.ignore_patterns("target", ".finch-cache", ".DS_Store", "__pycache__")


def source_digest(root):
    """Bind an evidence directory to the build inputs, including the proofs."""
    files = [root / name for name in COPY_FILES]
    for name in COPY_DIRS:
        for parent, dirs, children in os.walk(root / name):
            dirs[:] = sorted(set(dirs) - IGNORE(parent, dirs))
            files.extend(Path(parent) / f for f in sorted(set(children) - IGNORE(parent, children)))
    digest = hashlib.sha256()
    for p in files:
        digest.update(p.relative_to(root).as_posix().encode() + b"\0")
        digest.update(hashlib.sha256(p.read_bytes()).digest())
    return digest.hexdigest()


def control_record(package, phase, names, text, controls):
    _, covers = clean_result(text, names)
    parts = HARNESS.split(text)
    # A different set of reachable assertions on the restored source is a
    # reason to investigate even when both proof invocations passed.
    checks = {name: re.findall(r"^ \*\* .+$", body, re.MULTILINE)
              for name, body in zip(parts[1::2], parts[2::2])}
    if phase == "restored" and controls[-1]["checks"] != checks:
        raise ValueError(f"{package} restored proof obligations changed")
    controls.append(dict(package=package, phase=phase, proofs=names, covers=covers, checks=checks))
    return covers


def fingerprint(case, original, changed):
    return dict(id=case.id, harness=case.harness, path=case.path, expected=case.expect,
                original_sha256=hashlib.sha256(original.encode()).hexdigest(),
                mutant_sha256=hashlib.sha256(changed.encode()).hexdigest())


def report(count, total, controls, digest, hashes):
    return dict(caught=count, total=total, controls=controls, source_sha256=digest,
                logs_sha256=hashes,
                gate_sha256={p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in
                             (Path(__file__), Path(__file__).with_name("kani_results.py"), INVENTORY)},
                catalog_sha256=hashlib.sha256(CATALOG.read_bytes()).hexdigest())


def replay(out, selected):
    """Recheck a complete run without executing the solver or any saved code."""
    records = json.loads((out / "results.json").read_text())
    if not isinstance(records, list) or len(records) != len(selected):
        raise ValueError("result count differs from the selection")
    summary = json.loads((out / "summary.json").read_text())
    if not isinstance(summary, dict) or not isinstance(summary.get("logs_sha256"), dict):
        raise ValueError("missing log digests")
    expected_logs = summary["logs_sha256"]
    hashes = {}
    controls = []
    seen = set()
    for package in sorted({case.package for case in selected}):
        names = sorted({case.harness for case in selected if case.package == package})
        for phase in ("baseline", "restored"):
            log = out / f"{package}-{phase}.log"
            text = read_log(log, hashes, expected_logs)
            control_record(package, phase, names, text, controls)
    by_id = {case.id: case for case in selected}
    for row in records:
        if not isinstance(row, dict) or not isinstance(row.get("id"), str):
            raise ValueError("invalid result record")
        case = by_id.get(row["id"])
        if not case or case.id in seen:
            raise ValueError("unknown or duplicate mutation")
        seen.add(case.id)
        original = (ROOT / case.path).read_text()
        expected = fingerprint(case, original, case.apply(original))
        if any(row.get(k) != v for k, v in expected.items()):
            raise ValueError(f"{case.id} does not match the source and catalog")
        text = read_log(out / f"{case.id}.log", hashes, expected_logs)
        if row.get("result") != "caught" or classify(case, row.get("exit_code"), text) != "caught":
            raise ValueError(f"{case.id} was not caught")
    if summary != report(len(seen), len(selected), controls, source_digest(ROOT), hashes):
        raise ValueError("summary differs from the logs, catalog or build inputs")
    print(f"Replayed {len(seen)} faults and {len(controls)} clean controls")
    return True


def copy_build_inputs(work):
    """Use an isolated source copy and never reuse the caller's build output."""
    for file in COPY_FILES:
        shutil.copyfile(ROOT / file, work / file)
    for folder in COPY_DIRS:
        shutil.copytree(ROOT / folder, work / folder, ignore=IGNORE)


def run(work, selected, out, timeout):
    copy_build_inputs(work)
    digest = source_digest(work)
    records = []
    controls = []
    hashes = {}
    for package in sorted({case.package for case in selected}):
        group = [case for case in selected if case.package == package]
        names = sorted({case.harness for case in group})

        def control(phase):
            log = out / f"{package}-{phase}.log"
            if prove(work, package, names, log, timeout):
                raise ValueError(f"{phase} failed, see {log}")
            text = read_log(log, hashes)
            covers = control_record(package, phase, names, text, controls)
            print(f"{package} {phase} — {len(names)} proofs, {covers} covers", flush=True)

        control("baseline")
        for case in group:
            path = work / case.path
            original = path.read_text()
            log = out / f"{case.id}.log"
            started = time.monotonic()
            changed = case.apply(original)
            path.write_text(changed)
            try:
                code = prove(work, package, [case.harness], log, timeout)
            finally:
                path.write_text(original)
            text = read_log(log, hashes)
            try:
                result = classify(case, code, text)
            except ValueError as error:
                result = "inconclusive"
                print(f"{case.id} — {error}", flush=True)
            elapsed = round(time.monotonic() - started, 2)
            print(f"{result} {case.id} ({elapsed}s)", flush=True)
            records.append(dict(**fingerprint(case, original, changed), result=result,
                                seconds=elapsed, exit_code=code))
            (out / "results.json").write_text(json.dumps(records, indent=2) + "\n")
        control("restored")
    count = sum(row["result"] == "caught" for row in records)
    # Only write the final report after the last restored control passes.
    if source_digest(work) != digest:
        raise ValueError("copy differs after restoration")
    summary = report(count, len(selected), controls, digest, hashes)
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(f"{count} of {len(selected)} mutations caught and clean controls passed")
    return count == len(selected)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    choice = parser.add_mutually_exclusive_group()
    choice.add_argument("--case", action="append", help="run only this case (repeatable)")
    choice.add_argument("--part", help="run one share of the cases, such as 1/3")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--list", action="store_true", help="validate the catalog without running Kani")
    mode.add_argument("--output", type=Path, help="new directory for logs and results")
    mode.add_argument("--replay", type=Path, help="check saved results and logs against this checkout")
    # As long as verify-kani.sh allows. proof_constant_publication needs more than four minutes.
    parser.add_argument("--timeout", type=int, default=600, help="seconds per harness")
    args = parser.parse_args()
    selected = cases()
    if args.case:
        selected = [c for c in selected if c.id in args.case]
        if not selected or len(selected) != len(args.case):
            parser.error("unknown or repeated mutation name")
    if args.part:
        selected = part(selected, args.part)
    if args.list:
        for case in selected:
            print(case.id, case.harness)
        return True
    if args.replay:
        return replay(args.replay, selected)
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
