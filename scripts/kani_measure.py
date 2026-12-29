#!/usr/bin/env python3
"""Measure selected finch-rt proofs in a clean build with the usual Kani limits."""

import argparse
from collections import Counter
import csv
from pathlib import Path
import re
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_mutations import ROOT, clean_result, copy_build_inputs, prove, source_digest
from kani_reach import RUNTIME_BATCHES, inventory
from kani_results import HARNESS
from runtime_traces.host_lock import macos_run


def short(name):
    return name.rsplit("::", 1)[-1]


def select(rows, requested):
    """Resolve each argument to exactly one scheduled runtime proof."""
    if not requested:
        raise ValueError("select at least one finch-rt proof")
    available = {name for batch, name in rows if batch in RUNTIME_BATCHES}
    proofs = []
    for arg in requested:
        matches = sorted(name for name in available if arg in (name, short(name)))
        if not matches:
            raise ValueError(f"unknown finch-rt proof {arg}")
        if len(matches) > 1:
            raise ValueError(f"ambiguous name {arg}, choose one of {', '.join(matches)}")
        if matches[0] in proofs:
            raise ValueError(f"repeated proof {matches[0]}")
        proofs.append(matches[0])
    return proofs


def measurements(output, proofs, peaks):
    # Kani can exit successfully after missing a cover goal. Apply the
    # same per-proof minimums as the mutation gate's clean controls.
    count, covers = clean_result(output, proofs)
    names = Counter(map(short, proofs))
    rows = []
    parts = HARNESS.split(output)
    for name, body in zip(parts[1::2], parts[2::2]):
        times = re.findall(r"^Verification Time: *(.*)$", body, re.M)
        if len(times) != 1 or not re.fullmatch(r"[0-9]+(?:\.[0-9]+)?s", times[0]):
            raise ValueError(f"expected one verification time for {name}")
        # The monitor sees just the final symbol. Short runs can finish
        # between samples, and a shared name cannot identify a single peak.
        key = short(name)
        peak = peaks.get(key) if names[key] == 1 else None
        rows.append((name, float(times[0][:-1]), peak))
    return count, covers, rows


def measure(work, out, requested):
    copy_build_inputs(work)
    inventory(work, out)
    with (out / "selection.tsv").open() as source:
        proofs = select(csv.reader(source, delimiter="\t"), requested)
    (out / "source.sha256").write_text(source_digest(work) + "\n")
    log, peaks = out / "kani.log", out / "peaks.tsv"
    if prove(work, "finch-rt", proofs, log, 600, peaks=peaks):
        raise ValueError(f"Kani failed, see {log}")
    with peaks.open() as source:
        memory = {name: int(mib) for mib, name in csv.reader(source, delimiter="\t")}
    count, covers, rows = measurements(log.read_text(), proofs, memory)
    with (out / "measurements.tsv").open("w") as report:
        print("harness", "seconds", "peak_mib", sep="\t", file=report)
        for name, seconds, peak in rows:
            print(name, seconds, peak if peak is not None else "", sep="\t", file=report)
            rss = f"{peak:,} MiB" if peak is not None else "peak unavailable"
            print(f"{seconds:7.2f} s  {rss:>16}  {name}")
    total = sum(seconds for _, seconds, _ in rows)
    print(f"Proofs verified {count}    Cover goals reached {covers}    Verification time {total:.2f} s")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("proof", nargs="+", help="full proof path or unique function name")
    parser.add_argument("--output", type=Path, help="new directory for logs and measurements.tsv")
    args = parser.parse_args()
    if args.output:
        out = args.output.resolve()
        out.mkdir(parents=True)
    else:
        (ROOT / "target").mkdir(exist_ok=True)
        out = Path(tempfile.mkdtemp(prefix="kani-measure-", dir=ROOT / "target"))
    print(f"Evidence in {out}", flush=True)
    with macos_run(), tempfile.TemporaryDirectory(prefix="finch-measure-") as temp:
        measure(Path(temp).resolve(), out, args.proof)


if __name__ == "__main__":
    try:
        main()
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        sys.exit(f"Kani measurement failed — {error}")
