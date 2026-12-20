#!/usr/bin/env python3
"""Compare Finch time-zone projections and local-time policies with Python zoneinfo."""

import argparse
from datetime import datetime, timezone
from io import BytesIO
from pathlib import Path
import struct
import subprocess
import sys
import tempfile
from zoneinfo import ZoneInfo, available_timezones

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "stress/stdlib/zones.finch"
DATABASE = Path("/usr/share/zoneinfo")  # The same files as TimeZone.iana.
# Include negative DST, half-hour transitions, a skipped day, and historical
# offsets with a seconds component. Names must exist on every native CI runner.
ZONES = (
    "UTC", "Africa/Casablanca", "America/New_York", "America/St_Johns",
    "America/Sao_Paulo", "Asia/Kathmandu", "Asia/Tokyo", "Australia/Lord_Howe",
    "Europe/Amsterdam", "Europe/Dublin", "Pacific/Apia", "Pacific/Chatham",
)


def transitions(data):
    """Read only the UTC transition times. Leave offset and rule handling to zoneinfo."""
    def counts(start):
        return struct.unpack_from(">6I", data, start + 20)

    start, code = 0, "i"
    if data[4]:  # TZif v2+ puts the full 64-bit rules after the legacy block.
        utc, std, leaps, times, types, chars = counts(0)
        start = 44 + utc + std + 8 * leaps + 5 * times + 6 * types + chars
        code = "q"
    times = counts(start)[3]
    return struct.unpack_from(f">{times}{code}", data, start + 44)


def epoch(year, month):
    return int(datetime(year, month, 15, 12, tzinfo=timezone.utc).timestamp())


def local(zone, seconds):
    return datetime.fromtimestamp(seconds, timezone.utc).astimezone(zone)


def choices(wall):
    # PEP 495 fold=0 chooses the pre-transition offset. In a gap that
    # maps to the later instant, whereas in a repeated hour it maps earlier.
    before = int(wall.replace(fold=0).timestamp())
    after = int(wall.replace(fold=1).timestamp())
    kind = "unique" if before == after else "gap" if before > after else "fold"
    return f"{min(before, after)}|{max(before, after)}|{before}|{kind}"


def samples(zone, data):
    instants = {
        epoch(year, month)
        for year in (100, 1800, 1879, 1915, 1970, 2005, 2039, 2101, 2399, 2400, 2499, 9998)
        for month in (1, 4, 7, 10)
    }
    walls = set()
    for ts in transitions(data):
        if not epoch(2, 1) < ts < epoch(9998, 12):  # Exclude sentinels.
            continue
        instants.update((ts - 1800, ts - 1, ts, ts + 1, ts + 1800))
        old = int(local(zone, ts - 1).utcoffset().total_seconds())
        new = int(local(zone, ts).utcoffset().total_seconds())
        if old != new:
            # Exercise the entire interval's edges. No instant maps into a gap.
            lo, hi = sorted((ts + old, ts + new))
            walls.update((lo - 1, lo, (lo + hi) // 2, hi - 1, hi))
    for ts in sorted(instants):
        point = local(zone, ts)
        offset = int(point.utcoffset().total_seconds())
        daylight = str(bool(point.dst())).lower()
        civil = point.replace(tzinfo=None).isoformat()
        yield str(ts), f"{offset}|{point.tzname()}|{daylight}|{civil}|{choices(point)}"
    for value in sorted(walls):
        wall = datetime.fromtimestamp(value, timezone.utc).replace(tzinfo=zone)
        yield wall.replace(tzinfo=None).isoformat(), choices(wall)


def compare(exe, name, cases):
    # Bound argument sizes even for zones with hundreds of explicit transitions.
    for start in range(0, len(cases), 1024):
        batch = cases[start:start + 1024]
        inputs = [key for key, _ in batch]
        run = subprocess.run([exe, name, *inputs], text=True, capture_output=True, timeout=60)
        answers = run.stdout.splitlines()
        if run.returncode or run.stderr or len(answers) != len(batch):
            key = inputs[min(len(answers), len(inputs) - 1)]
            sys.exit(f"{exe.name} {name} near {key} exited {run.returncode}, "
                     f"{len(answers)}/{len(batch)} answers\n{run.stderr}")
        for (key, expected), actual in zip(batch, answers):
            if actual != expected:
                sys.exit(f"{exe.name} {name} {key}\nexpected {expected!r}\nreceived {actual!r}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--all", action="store_true", help="include all shared system zones")
    options = parser.parse_args()
    runtime = options.runtime_lib or options.compiler.with_name("libfinch_rt.a")
    if not options.compiler.is_file() or not runtime.is_file():
        parser.error("Build finchc and finch-rt first or specify --compiler and --runtime-lib")
    names = set(ZONES)
    if options.all:
        names.update(name for name in available_timezones() if (DATABASE / name).is_file())
    with tempfile.TemporaryDirectory() as tmp:
        executables = []
        for profile, flags in (("debug", []), ("release", ["--release"])):
            exe = Path(tmp) / profile
            subprocess.run([
                options.compiler, "build", SOURCE, "--runtime-lib", runtime,
                "--no-cache", "-o", exe, *flags,
            ], cwd=ROOT, check=True, timeout=120)
            executables.append(exe)
        total = 0
        for name in sorted(names):
            data = (DATABASE / name).read_bytes()
            zone = ZoneInfo.from_file(BytesIO(data), key=name)
            cases = list(samples(zone, data))
            for exe in executables:
                compare(exe, name, cases)
            total += len(cases)
        print(f"Checked {total} cases in {len(names)} zones per profile (debug and release)")


if __name__ == "__main__":
    main()
