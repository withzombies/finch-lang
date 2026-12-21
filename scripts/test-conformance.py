#!/usr/bin/env python3
"""Check JSON, TOML, regex and Unicode fixtures through native Finch."""

import argparse
from base64 import b64decode
from collections import deque
import gzip
import json
import math
from pathlib import Path
import re
import struct
import subprocess
import tempfile

try:
    import tomllib
except ImportError:  # Optional second reader on Python 3.11 and newer.
    tomllib = None


ROOT = Path(__file__).resolve().parents[1]
DATA = ROOT / "stress" / "stdlib" / "conformance"
COUNTS = {"json": 318, "toml": 717, "regex": 485, "graphemes": 853, "normalization": 20171}


def rows(suite):
    with gzip.open(DATA / (suite + ".jsonl.gz"), "rt", encoding="utf-8") as source:
        data = [json.loads(line) for line in source]
    if len(data) != COUNTS[suite] or len({row[0] for row in data}) != len(data):
        raise ValueError(f"missing or repeated rows in {suite}")
    return data


def json_cases(directory):
    # JSONTestSuite leaves i_ cases to the implementation. Finch accepts
    # these as complete JSON. Conversion to a particular type may still fail.
    accepted = {
        "i_number_double_huge_neg_exp.json",
        "i_number_real_underflow.json",
        "i_number_too_big_neg_int.json",
        "i_number_too_big_pos_int.json",
        "i_number_very_big_negative_int.json",
        "i_structure_500_nested_arrays.json",
    }
    duplicates = {"y_object_duplicated_key.json", "y_object_duplicated_key_and_value.json"}
    for index, (name, encoded) in enumerate(rows("json")):
        data = b64decode(encoded, validate=True)
        # The largest cases exceed the per-argument limit on Linux.
        path = directory / f"{index}.json"
        path.write_bytes(data)
        if name in duplicates:
            expected = "duplicate"
        elif name.startswith("y_") or name in accepted:
            expected = "accepted"
        else:
            try:
                data.decode("utf-8")
            except UnicodeDecodeError:
                expected = "encoding"
            else:
                expected = "syntax"
        yield name, str(path), expected


def timestamp(value):
    value = re.sub(r"[+-]00:00$", "Z", value.upper().replace(" ", "T"))
    return re.sub(r"\.\d+", lambda m: m[0].rstrip("0").rstrip("."), value)


def float_bits(value):
    # A TOML NaN has no required payload. Preserve signed zero and infinities.
    return "nan" if math.isnan(value) else struct.pack(">d", value).hex()


def toml_expected(node):
    if isinstance(node, list):
        return list(map(toml_expected, node))
    if not isinstance(node.get("type"), str):
        return {key: toml_expected(value) for key, value in node.items()}
    kind, value = node["type"], node["value"]
    if kind == "string":
        return "s", value
    if kind == "float":
        return "f", float_bits(float(value))
    if kind == "integer":
        return "i", str(int(value))
    if kind == "bool":
        return "b", value
    if "time" in kind or "date" in kind:
        return "d", timestamp(value)
    raise ValueError(f"unknown TOML type {kind}")


def toml_cases():
    for name, encoded, tree in rows("toml"):
        data = b64decode(encoded, validate=True)
        if name.startswith("valid/"):
            expected = toml_expected(tree)
        else:
            try:
                data.decode("utf-8")
            except UnicodeDecodeError:
                expected = "encoding"
            else:
                expected = "invalid"
        yield name, "x" + data.hex(), expected


def unhex(value):
    return bytes.fromhex(value).decode("utf-8")


def read_toml(tokens):
    """Read the client's typed tree, comparing tables independently of order."""
    token = tokens.popleft()
    if token == "a":
        items = []
        while tokens[0] != "]":
            items.append(read_toml(tokens))
        tokens.popleft()
        return items
    if token == "t":
        table = {}
        while tokens[0] != "}":
            name = tokens.popleft()
            if not name.startswith("k") or unhex(name[1:]) in table:
                raise ValueError("missing or repeated table key")
            table[unhex(name[1:])] = read_toml(tokens)
        tokens.popleft()
        return table
    kind, value = token[0], token[1:]
    if kind == "f":
        return kind, float_bits(struct.unpack(">d", int(value).to_bytes(8, "big"))[0])
    if kind == "s":
        return kind, unhex(value)
    if kind == "d":
        return kind, timestamp(unhex(value))
    return kind, value


def check_toml(line, expected):
    if isinstance(expected, str):
        return line == expected
    original, roundtrip, encoded = line.split("|")
    for tree in (original, roundtrip):
        tokens = deque(tree.split(","))
        if read_toml(tokens) != expected or tokens:
            return False
    if tomllib is not None:
        tomllib.loads(unhex(encoded))
    return True


def regex_cases():
    for name, test in rows("regex"):
        text = test["haystack"].encode("utf-8")
        matches = test["matches"]
        # Upstream supplies either full spans or capture vectors. An
        # absent group [] is different from an empty match [i, i].
        grouped = bool(matches) and isinstance(matches[0][0], list)
        argument = ":".join((
            "x" + test["regex"].encode("utf-8").hex(),
            "x" + text.hex(),
            str(test.get("match-limit", 0)),
            "1" if test.get("case-insensitive") else "0",
            "1" if grouped else "0",
        ))
        if not test.get("compiles", True):
            yield name, argument, "invalid"
            continue

        def span(bounds):
            if not bounds:
                return "-"
            start, end = bounds
            if not 0 <= start <= end <= len(text):
                raise ValueError(f"{name} has an invalid span {bounds}")
            return f"{start},{end},{text[start:end].hex()}"

        full = [m[0] for m in matches] if grouped else matches
        expected = "matches:" + "|".join(map(span, full))
        if grouped:
            expected += ";groups:" + "|".join(map(span, matches[0]))
        yield name, argument, expected


def hex_scalars(sequence):
    return "".join(chr(int(cp, 16)) for cp in sequence.split()).encode("utf-8").hex()


def grapheme_cases():
    for number, text in rows("graphemes"):
        parts = [hex_scalars(s.replace("×", " ")) for s in text.split("÷") if s.strip()]
        split = len(parts) // 2
        expected = "|".join((str(len(parts)), "".join(parts[:split]),
                             "".join(parts[split:]), ",".join(parts)))
        yield f"line {number}", "x" + "".join(parts), expected


def normalization_cases():
    # UAX #15 defines all four forms of each of the five input columns.
    for number, text in rows("normalization"):
        values = [hex_scalars(s) for s in text.split(";")[:5]]
        normal = " ".join(values[1:5])
        compatible = " ".join(values[3:5] * 2)
        for i, value in enumerate(values):
            yield f"line {number} c{i + 1}", "x" + value, normal if i < 3 else compatible


def check_batch(exe, suite, batch):
    try:
        run = subprocess.run(
            [exe, suite, *(arg for _, arg, _ in batch)],
            capture_output=True, encoding="utf-8", timeout=45,
        )
        lines = run.stdout.splitlines()
        if run.returncode or run.stderr or len(lines) != len(batch):
            raise ValueError(
                f"exit {run.returncode}, {len(lines)} of {len(batch)} replies, {run.stderr[:240]}"
            )
    except (subprocess.TimeoutExpired, ValueError) as exc:
        # Report an individual upstream case on a crash. A failure that only
        # occurs in a batch must also fail the run.
        if len(batch) > 1:
            mid = len(batch) // 2
            check_batch(exe, suite, batch[:mid])
            check_batch(exe, suite, batch[mid:])
        raise SystemExit(f"{exe.name} {suite} {batch[0][0]}..{batch[-1][0]}: {exc}") from exc
    for (name, _, expected), line in zip(batch, lines):
        try:
            correct = check_toml(line, expected) if suite == "toml" else line == expected
        except (IndexError, ValueError, OverflowError) as exc:
            raise SystemExit(f"{exe.name} {suite} {name}: {exc}") from exc
        if not correct:
            raise SystemExit(
                f"{exe.name} {suite} {name}: expected {str(expected)[:300]}, got {line[:300]}"
            )


def check_suite(exe, directory, suite):
    cases = {
        "json": lambda: json_cases(directory),
        "toml": toml_cases,
        "regex": regex_cases,
        "graphemes": grapheme_cases,
        "normalization": normalization_cases,
    }
    batch = []
    size = count = 0
    for case in cases[suite]():
        if len(batch) == 512 or size + len(case[1]) > 96000:
            check_batch(exe, suite, batch)
            batch, size = [], 0
        batch.append(case)
        size += len(case[1])
        count += 1
    if batch:
        check_batch(exe, suite, batch)
    print(f"{exe.name} {suite}: {count:,} passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--suite", action="append", choices=COUNTS)
    opts = parser.parse_args()
    runtime = opts.runtime_lib or opts.compiler.with_name("libfinch_rt.a")
    if not opts.compiler.is_file() or not runtime.is_file():
        parser.error("Build finchc and finch-rt first or specify --compiler and --runtime-lib")
    with tempfile.TemporaryDirectory(prefix="finch-conformance-") as path:
        directory = Path(path)
        for name, flags in (("debug", []), ("release", ["--release"])):
            exe = directory / name
            subprocess.run([
                opts.compiler, "build", DATA / "client.finch", "--runtime-lib", runtime,
                "--no-cache", "-o", exe, *flags,
            ], check=True, timeout=180)
            for suite in opts.suite or COUNTS:
                check_suite(exe, directory, suite)


if __name__ == "__main__":
    main()
