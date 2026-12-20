"""Rebuild the offline fixtures from local upstream checkouts. See README.md."""

import argparse
from base64 import b64encode
from gzip import GzipFile
import json
from pathlib import Path
import shutil

HERE = Path(__file__).resolve().parent


def write(name, rows):
    # Pin the timestamp and omit local pathnames. Each line is one original case.
    with (HERE / (name + ".jsonl.gz")).open("wb") as output:
        with GzipFile(filename="", fileobj=output, mode="wb", mtime=0) as archive:
            for row in rows:
                archive.write((json.dumps(row, separators=(",", ":")) + "\n").encode())


def json_rows(root):
    for file in sorted((root / "test_parsing").glob("*.json")):
        yield file.name, b64encode(file.read_bytes()).decode("ascii")


def toml_rows(root):
    tests = root / "tests"
    for name in (tests / "files-toml-1.0.0").read_text().splitlines():
        if not name.endswith(".toml"):
            continue
        file = tests / name
        expected = None
        if name.startswith("valid/"):
            expected = json.loads(file.with_suffix(".json").read_bytes())
        yield name, b64encode(file.read_bytes()).decode("ascii"), expected


def unicode_rows(file):
    for number, raw in enumerate(file.read_text(encoding="utf-8").splitlines(), 1):
        data = raw.partition("#")[0].strip()
        if data and not data.startswith("@"):
            yield number, data


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("json", "toml", "unicode"):
        parser.add_argument("--" + arg, type=Path, required=True)
    opts = parser.parse_args()
    for name, root in vars(opts).items():
        shutil.copyfile(root / "LICENSE", HERE / ("LICENSE-" + name))
    write("json", json_rows(opts.json))
    write("toml", toml_rows(opts.toml))
    write("graphemes", unicode_rows(opts.unicode / "GraphemeBreakTest.txt"))
    write("normalization", unicode_rows(opts.unicode / "NormalizationTest.txt"))


if __name__ == "__main__":
    main()
