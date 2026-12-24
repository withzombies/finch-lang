#!/usr/bin/env python3
"""Measure which unsafe bodies their named proofs can enter.

This diagnostic copies production Rust and inserts cover goals after opening
braces. A reached marker says nothing about later branches or assertions.
Use the unmodified verification and mutation gates for those.
"""

import argparse
from collections import Counter, defaultdict
import csv
from dataclasses import dataclass
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_mutations import ROOT, copy_build_inputs, prove, source_digest
from kani_results import CHECKS, COVERS, HARNESS, require_summary
from runtime_traces.host_lock import macos_run

MARK = re.compile(r' - Status: ([A-Z_]+)\s+- Description: "finch_(site\d+)"')
COLUMNS = ["file", "line", "column", "kind", "entry_byte", "proofs"]


@dataclass(frozen=True)
class Site:
    key: str
    file: str
    line: int
    column: int
    kind: str
    entry: int
    proofs: tuple


# The file list detects missing inventory rows. Include *new* ARC files
# and unsafe operations outside finch-rt even before they have a row here.
ARC = Path("crates/finch-rt/src/arc")
REQUIRED_RUNTIME = {
    "crates/finch-rt/src/arc/actors.rs",
    "crates/finch-rt/src/arc/obj_claim.rs",
    "crates/finch-rt/src/arc/cycles.rs",
    "crates/finch-rt/src/arc/cycles/current.rs",
    "crates/finch-rt/src/arc/cycles/trial.rs",
    "crates/finch-rt/src/arc/header.rs",
    "crates/finch-rt/src/arc/outcome.rs",
    "crates/finch-rt/src/arc/publication.rs",
    "crates/finch-rt/src/arc/retire.rs",
    "crates/finch-rt/src/arc/rt_handle.rs",
    "crates/finch-rt/src/arc/weak.rs",
    "crates/finch-rt/src/arc/destroy.rs",
    "crates/finch-rt/src/collections/array.rs",
    "crates/finch-rt/src/collections/array_edit.rs",
    "crates/finch-rt/src/collections/buffer.rs",
    "crates/finch-rt/src/collections/dict.rs",
    "crates/finch-rt/src/collections/elem.rs",
    "crates/finch-rt/src/collections/keys.rs",
    "crates/finch-rt/src/collections/pin.rs",
    "crates/finch-rt/src/collections/set.rs",
    "crates/finch-rt/src/collections/string.rs",
    "crates/finch-rt/src/collections/table.rs",
    "crates/finch-rt/src/collections/table/edit.rs",
    "crates/finch-rt/src/ffi/buffer.rs",
    "crates/finch-rt/src/io/finch_io.rs",
    "crates/finch-rt/src/io/socket/native.rs",
    "crates/finch-rt/src/stream/pipe.rs",
}
REQUIRED_CRATES = {"finch-abi", "finch-bindgen", "finch-runtime"}
RUNTIME_BATCHES = {"runtime", "streams", "scheduler"}


def required_sites(sites):
    executable = [s for s in sites if s.entry]
    missing = REQUIRED_RUNTIME - {s.file for s in executable}
    absent = REQUIRED_CRATES - {Path(s.file).parts[1] for s in executable}
    if missing or absent:
        raise ValueError(f"missing required production sites in {sorted(missing | absent)}")
    return [s for s in sites if s.file in REQUIRED_RUNTIME
            or Path(s.file).is_relative_to(ARC)
            or Path(s.file).parts[1] != "finch-rt"]


def require_entries(counts):
    missed = {key: n for key, n in counts.items() if key not in {"reached", "declaration"} and n}
    if not counts.get("reached") or missed:
        raise ValueError(f"missing entry witnesses {missed}, see reach.tsv")


def inventory(work, out):
    path = out / "sites.tsv"
    env = dict(os.environ, FINCH_KANI_SITES=str(path),
               FINCH_KANI_INVENTORY=str(out / "selection.tsv"),
               CARGO_TARGET_DIR=str(work / "target"), CARGO_BUILD_BUILD_DIR=str(work / "target"),
               CARGO_PROFILE_DEV_STRIP="none", CARGO_INCREMENTAL="0")
    # Emitted shims have a standalone verification program. This pass covers
    # Rust compiled from crates/ including the kernels used by those shims.
    env.pop("FINCH_BINDGEN_AUDIT_DIR", None)
    cmd = ["cargo", "test", "--locked", "-p", "finch-rt", "--no-default-features",
           "--test", "unsafe_kani_coverage", "--", "--nocapture"]
    with (out / "inventory.log").open("x") as log:
        subprocess.run(cmd, env=env, cwd=work, check=True, stdout=log, stderr=subprocess.STDOUT)
    with path.open() as rows:
        table = csv.DictReader(rows, delimiter="\t")
        if table.fieldnames != COLUMNS:
            raise ValueError("unknown site inventory format")
        sites = [Site(f"site{i:05}", row["file"], int(row["line"]), int(row["column"]),
                      row["kind"], int(row["entry_byte"] or 0), tuple(row["proofs"].split(",")))
                 for i, row in enumerate(table)]
    if not sites:
        raise ValueError("empty site inventory")
    return sites


def instrument(work, sites):
    edits = defaultdict(dict)
    for site in sites:
        if not site.entry:
            continue
        path = (work / site.file).resolve()
        if not path.is_relative_to(work / "crates") or path.suffix != ".rs":
            raise ValueError(f"unexpected production path {site.file}")
        if site.entry in edits[path]:
            raise ValueError(f"two operations claim one entry in {site.file}")
        edits[path][site.entry] = site.key
    for path, offsets in edits.items():
        raw = path.read_bytes()
        for pos, key in sorted(offsets.items(), reverse=True):
            if pos < 1 or raw[pos - 1:pos] != b"{":
                raise ValueError(f"no opening brace at {path}:{pos}")
            # Byte offsets come from syn. Do not move line numbers, reformat
            # macros or instrument a signed or foreign declaration as a body.
            raw = raw[:pos] + f' kani::cover!(true, "finch_{key}"); '.encode() + raw[pos:]
        path.write_bytes(raw)


def observations(text, expected, keys):
    parts = HARNESS.split(text)
    names = parts[1::2]
    if not names or len(set(names)) != len(names) or set(names) != set(expected):
        raise ValueError("wrong harness selection for entry audit")
    n = len(names)
    require_summary(text, f"Complete - {n} successfully verified harnesses, 0 failures, {n} total.")
    for proof, body in zip(names, parts[2::2]):
        if (re.findall(r"^VERIFICATION:- .+$", body, re.M) != ["VERIFICATION:- SUCCESSFUL"]
                or body.splitlines().count("SUMMARY:") != 1):
            raise ValueError(f"incomplete report for {proof}")
        summary = body.split("SUMMARY:")[-1].split("VERIFICATION:-")[0].splitlines()
        checks = [m for line in summary if (m := CHECKS.fullmatch(line))]
        covers = [m for line in summary if (m := COVERS.fullmatch(line))]
        if (len(checks) != 1 or int(checks[0][1]) or int(checks[0][2]) <= int(checks[0][3] or 0)
                or len(covers) > 1):
            raise ValueError(f"invalid check counts for {proof}")
        markers = MARK.findall(body)
        if len(markers) != body.count(' - Description: "finch_site'):
            raise ValueError(f"unknown marker format in {proof}")
        hits = sum(status == "SATISFIED" for status, _ in markers)
        if markers and (not covers or len(markers) > int(covers[0][2]) or hits > int(covers[0][1])):
            raise ValueError(f"invalid cover counts for {proof}")
        for status, key in markers:
            if key not in keys or status not in {"SATISFIED", "UNSATISFIABLE", "UNREACHABLE"}:
                raise ValueError(f"unexpected marker {key} with status {status}")
            yield key, proof, status


def classify(site, seen):
    if not site.entry:
        return "declaration"
    matching = {s for proof, s in seen if proof in site.proofs}
    if "SATISFIED" in matching:
        return "reached"
    if matching:
        return "unreached"
    return "not emitted"


def audit(work, out, args):
    copy_build_inputs(work)
    digest = source_digest(work)
    sites = inventory(work, out)
    if args.required:
        sites = required_sites(sites)
    if args.file:
        missing = set(args.file) - {site.file for site in sites}
        if missing:
            raise ValueError(f"no production sites in {sorted(missing)}")
        sites = [s for s in sites if s.file in args.file]
    instrument(work, sites)
    with (out / "selection.tsv").open() as f:
        batches = {("finch-rt" if batch in RUNTIME_BATCHES else batch, proof): batch
                   for batch, proof in csv.reader(f, delimiter="\t")}
    groups = defaultdict(set)
    for site in sites:
        for proof in site.proofs:
            package = Path(site.file).parts[1]
            batch = batches.get((package, proof))
            if batch is None:
                raise ValueError(f"unscheduled proof {package}::{proof}")
            groups[batch].add(proof)
    seen = defaultdict(set)
    keys = {s.key for s in sites}
    for batch, names in sorted(groups.items()):
        package = "finch-rt" if batch in RUNTIME_BATCHES else batch
        log = out / (batch + ".log")
        print(f"Checking {batch} with {len(names)} harnesses", flush=True)
        if prove(work, package, sorted(names), log, args.timeout, output="regular"):
            raise ValueError(f"entry audit incomplete, see {log}")
        for key, proof, status in observations(log.read_text(), names, keys):
            seen[key].add((proof, status))
    counts = Counter()
    with (out / "reach.tsv").open("x", newline="") as f:
        rows = csv.writer(f, delimiter="\t", lineterminator="\n")
        rows.writerow(("file", "line", "column", "kind", "status", "assigned", "entered_by"))
        for site in sites:
            status = classify(site, seen[site.key])
            counts[status] += 1
            entered = sorted({p for p, s in seen[site.key] if s == "SATISFIED"})
            rows.writerow((site.file, site.line, site.column, site.kind, status,
                           ",".join(site.proofs), ",".join(entered)))
    summary = dict(source_sha256=digest, sites=len(sites), counts=counts,
                   harnesses=sum(map(len, groups.values())))
    (out / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
    print(dict(counts), "entry probes only")
    if args.required:
        require_entries(counts)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--required", action="store_true", help="fail on missing CI entry witnesses")
    selection.add_argument("--file", action="append", help="repo-relative Rust file, repeatable")
    parser.add_argument("--timeout", type=int, default=600, help="seconds per harness")
    parser.add_argument("--output", type=Path, help="new directory for raw logs and reach.tsv")
    args = parser.parse_args()
    if args.timeout < 1:
        parser.error("--timeout must be positive")
    if args.output:
        out = args.output.resolve()
        out.mkdir(parents=True)
    else:
        (ROOT / "target").mkdir(exist_ok=True)
        out = Path(tempfile.mkdtemp(prefix="kani-reach-", dir=ROOT / "target"))
    print(f"Evidence in {out}", flush=True)
    with macos_run(), tempfile.TemporaryDirectory(prefix="finch-reach-") as temp:
        audit(Path(temp).resolve(), out, args)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"Kani reachability audit failed — {error}")
