"""Rebuild the offline fixtures from local upstream checkouts. See README.md."""

import argparse
from base64 import b64encode
from gzip import GzipFile
import json
from pathlib import Path
import shutil
import tomllib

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


def regex_rows(root):
    # Restrict the upstream matrix to the public string-based Regex API.
    # Exclude byte mode, pattern sets and special search modes by feature,
    # never by the name or expected result of an individual test.
    fields = {
        "name", "regex", "haystack", "matches", "case-insensitive",
        "match-limit", "compiles", "unicode",
    }
    for file in sorted((root / "testdata").glob("*.toml")):
        # regex-lite is a separate engine with ASCII definitions of
        # Unicode character classes. The main regex suite omits it.
        if file.name == "regex-lite.toml":
            continue
        with file.open("rb") as source:
            tests = tomllib.load(source)["test"]
        for test in tests:
            if not test.keys() <= fields or not isinstance(test["regex"], str):
                continue
            if test.get("unicode", True):
                yield f"{file.name}/{test['name']}", test


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for arg in ("json", "toml", "unicode", "regex"):
        parser.add_argument("--" + arg, type=Path, required=True)
    opts = parser.parse_args()
    for name, root in vars(opts).items():
        license_name = "LICENSE-MIT" if name == "regex" else "LICENSE"
        shutil.copyfile(root / license_name, HERE / ("LICENSE-" + name))
    write("json", json_rows(opts.json))
    write("toml", toml_rows(opts.toml))
    write("regex", regex_rows(opts.regex))
    write("graphemes", unicode_rows(opts.unicode / "GraphemeBreakTest.txt"))
    write("normalization", unicode_rows(opts.unicode / "NormalizationTest.txt"))


if __name__ == "__main__":
    main()
