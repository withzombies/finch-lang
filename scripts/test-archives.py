#!/usr/bin/env python3
"""Exchange ZIP32 and USTAR archives between Finch and Python without extracting them."""

import argparse
import io
from pathlib import Path
import random
import struct
import subprocess
import tarfile
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]


class Pipe(io.BytesIO):
    """A writer that can't seek back to fill in local header lengths."""

    def seek(self, *args):
        raise io.UnsupportedOperation("pipe")


def entries():
    rng = random.Random("finch-archives")
    yield "birds/", None
    yield "birds/empty", b""
    yield "birds/π-🐦", b"Finch\n"
    yield "n" * 100, b"one name field"
    yield "p" * 155 + "/" + "q" * 100, b"both fields full"
    for size in (1, 509, 511, 512, 513, 65535, 65536, 65537):
        yield f"birds/{size}", rng.randbytes(size)


def make_tar(items):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        for name, data in items:
            entry = tarfile.TarInfo(name)
            if data is None:
                entry.type = tarfile.DIRTYPE
                archive.addfile(entry)
            else:
                entry.size = len(data)
                archive.addfile(entry, io.BytesIO(data))
    return buf.getvalue()


def make_zip(items, pipe, method):
    buf = Pipe() if pipe else io.BytesIO()
    with zipfile.ZipFile(buf, "w") as archive:
        archive.comment = b"Finch | file comment"
        for name, data in items:
            entry = zipfile.ZipInfo(name)
            entry.comment = b"entry comment"
            # Extended timestamp. Finch may ignore this metadata while
            # preserving the name, entry type and bytes.
            entry.extra = struct.pack("<HHBI", 0x5455, 5, 1, 42)
            if data is None:
                entry.external_attr = (0o40755 << 16) | 0x10
            archive.writestr(entry, data or b"", compress_type=method)
    return buf.getvalue()


def read_tar(path):
    with tarfile.open(path, "r:") as archive:
        for entry in archive:
            if entry.isdir():
                yield entry.name.rstrip("/") + "/", None
            elif entry.isfile():
                with archive.extractfile(entry) as file:
                    yield entry.name, file.read()
            else:
                raise ValueError(f"unexpected tar member {entry.name}")


def read_zip(path):
    with zipfile.ZipFile(path) as archive:
        for entry in archive.infolist():
            data = archive.read(entry)
            if entry.is_dir() and data:
                raise ValueError(f"nonempty directory {entry.filename}")
            yield entry.filename, None if entry.is_dir() else data


def check(exe, kind, case, data, *, entries=None, error=None):
    src = exe.with_suffix(".input")
    dst = exe.with_suffix(".output")
    src.write_bytes(data)
    dst.unlink(missing_ok=True)
    label = f"{exe.name} {case}"
    run = subprocess.run([exe, kind, src, dst], capture_output=True, text=True, timeout=30)
    if error is not None:
        if run.returncode != 1 or error not in run.stderr or dst.exists():
            raise SystemExit(f"{label} expected {error!r}, exited {run.returncode}\n{run.stdout}{run.stderr}")
        print(f"passed {label}")
        return
    if run.returncode or run.stderr:
        raise SystemExit(f"{label} exited {run.returncode}\n{run.stdout}{run.stderr}")
    read = read_zip if kind == "tar" else read_tar
    actual = list(read(dst))
    if len(actual) != len(entries):
        raise SystemExit(f"{label} expected {len(entries)} entries, got {len(actual)}")
    for item, wanted in zip(actual, entries):
        if item != wanted:
            raise SystemExit(f"{label} mismatched entry {wanted[0]!r} (read {item[0]!r})")
    print(f"passed {label} {len(entries)} entries")


def check_errors(exe):
    items = [("note", b"redwing")]
    stored = make_zip(items, False, zipfile.ZIP_STORED)
    corrupt = stored.replace(b"redwing", b"Redwing", 1)
    check(exe, "zip", "zip body CRC", corrupt, error="checksum mismatch")
    check(exe, "zip", "zip cut comment", stored[:-1], error="truncated data")
    # Finch deliberately supports a fixed set of extra fields.
    unknown = stored.replace(struct.pack("<HH", 0x5455, 5), struct.pack("<HH", 0xCAFE, 5))
    check(exe, "zip", "zip unknown metadata", unknown, error="unsupported archive feature: extra field")
    tar = make_tar(items)
    check(exe, "tar", "tar header checksum", b"N" + tar[1:], error="checksum mismatch")
    check(exe, "tar", "tar cut body", tar[:515], error="truncated data")
    check(exe, "tar", "tar one end block", tar[:1536], error="truncated data")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    args = parser.parse_args()
    runtime = args.runtime_lib or args.compiler.with_name("libfinch_rt.a")
    with tempfile.TemporaryDirectory() as temp:
        for name, flags in (("debug", []), ("release", ["--release"])):
            exe = Path(temp) / name
            subprocess.run([
                args.compiler, "build", ROOT / "stress/stdlib/archives.finch",
                "--runtime-lib", runtime, "--no-cache", "-o", exe, *flags,
            ], check=True, timeout=180)
            for items in ([], list(entries())):
                check(exe, "tar", "ustar", make_tar(items), entries=items)
                for pipe in (False, True):
                    for method in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED):
                        data = make_zip(items, pipe, method)
                        check(exe, "zip", f"zip pipe={pipe} method={method}", data, entries=items)
            check_errors(exe)


if __name__ == "__main__":
    main()
