"""Measure the release archiver against a loopback, chunked gzip response.

From the Finch workspace, run:
    cargo build --release -p finch-rt
    finchc build --release --runtime-lib target/release/libfinch_rt.a examples/web_archiver -o /tmp/archiver
    python3 examples/web_archiver/measure_streaming.py /tmp/archiver

Python 3.9+, macOS or Linux. The server, output directory and checks are
local. Peak RSS is for the archiver process alone, including its runtime.
"""

import argparse
import gzip
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import random
import sqlite3
import subprocess
import sys
import tempfile
import threading
import time
import zlib


BLOCK = 16_384
MIB = 1 << 20


def download_error(log, reason):
    log.seek(0)
    report = log.read().decode(errors="replace").rstrip()
    if "http request timed out" in report:
        reason = (
            "A download exceeded the archiver's 10-second request deadline. "
            "Try --sizes 1, then link the release Rust runtime for larger assets. "
            "From the repository root, pass --runtime-lib target/release/libfinch_rt.a "
            "to finchc build."
        )
    return RuntimeError(f"{report}\n{reason}")


def send_asset(handler, size, directory, seed):
    handler.send_response(200)
    handler.send_header("Content-Type", "image/png")
    handler.send_header("Content-Encoding", "gzip")
    handler.send_header("Transfer-Encoding", "chunked")
    handler.end_headers()
    compressor = zlib.compressobj(level=1, wbits=31)
    source = random.Random(seed)
    digest = hashlib.sha256()

    def chunk(payload):
        if payload:
            handler.wfile.write(b"%x\r\n" % len(payload))
            handler.wfile.write(payload)
            handler.wfile.write(b"\r\n")

    for start in range(0, size, BLOCK):
        data = source.randbytes(min(BLOCK, size - start))
        digest.update(data)
        chunk(compressor.compress(data))
        if start == 3 * BLOCK:
            # A client waiting for a complete download cannot make progress.
            chunk(compressor.flush(zlib.Z_SYNC_FLUSH))
            deadline = time.monotonic() + 5
            while not any(f.stat().st_size for f in directory.glob(".finch-*") if f.is_file()):
                if time.monotonic() >= deadline:
                    raise RuntimeError("no staged file write after the first 64 KiB")
                time.sleep(0.005)
    chunk(compressor.flush())
    handler.wfile.write(b"0\r\n\r\n")
    return digest.hexdigest()


def peak_rss(command, log, seconds):
    with subprocess.Popen(command, stdout=log, stderr=subprocess.STDOUT) as child:
        deadline = time.monotonic() + seconds
        while True:
            pid, status, usage = os.wait4(child.pid, os.WNOHANG)
            if pid:
                child.returncode = os.waitstatus_to_exitcode(status)
                if child.returncode:
                    raise download_error(log, f"archiver exited with status {child.returncode}")
                # Darwin reports bytes, Linux reports KiB.
                return usage.ru_maxrss / (MIB if sys.platform == "darwin" else 1024)
            if time.monotonic() >= deadline:
                child.kill()
                raise TimeoutError(f"archiver did not finish within {seconds} seconds")
            time.sleep(0.01)


def verify(root, size, expected):
    db = sqlite3.connect(root / "manifest.sqlite")
    try:
        rows = db.execute(
            "SELECT local_path, sha256, bytes, ok, gzipped FROM archived_entries"
        ).fetchall()
    finally:
        db.close()
    if len(rows) != len(expected) + 1 or any(
        (name, checksum, size, 1, 1) not in rows for name, checksum in expected.items()
    ):
        raise RuntimeError(f"unexpected manifest entries: {rows}")
    for name, checksum, count, ok, compressed in rows:
        digest = hashlib.sha256()
        length = 0
        with (root / name).open("rb") as original, gzip.open(root / (name + ".gz")) as copy:
            while True:
                part = original.read(BLOCK)
                if copy.read(BLOCK) != part:
                    raise RuntimeError(f"gzip contents differ for {name}")
                if not part:
                    break
                digest.update(part)
                length += len(part)
        if not ok or not compressed or length != count or digest.hexdigest() != checksum:
            raise RuntimeError(f"manifest disagrees with {name}")
    if any(root.rglob(".finch-*")):
        raise RuntimeError("unexpected leftover staging files")


def measure(binary, size, assets, workers):
    with tempfile.TemporaryDirectory(prefix="finch-stream-measure-") as folder, tempfile.TemporaryFile() as log:
        root = Path(folder)
        # Separate directories let the server wait for a write to each asset
        # independently, even when workers download several files at once.
        paths = {
            f"media/{i}/asset.png" if assets > 1 else "media/asset.png": 1001 + i
            for i in range(assets)
        }
        digests = []
        page = "".join(f'<img src="/{name}">' for name in paths)
        data = f"<html><body>{page}</body></html>".encode("ascii")

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                if self.path == "/":
                    self.send_response(200)
                    self.send_header("Content-Type", "text/html")
                    self.send_header("Content-Length", str(len(data)))
                    self.end_headers()
                    self.wfile.write(data)
                elif self.path.removeprefix("/") in paths:
                    name = self.path.removeprefix("/")
                    try:
                        digest = send_asset(self, size, (root / name).parent, paths[name])
                    except (BrokenPipeError, ConnectionResetError):
                        # A timeout closes the socket. Leave this asset missing
                        # so the main thread reports the client's diagnostic.
                        return
                    digests.append((name, digest))
                else:
                    self.send_error(404)

        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                command = [
                    binary, f"http://127.0.0.1:{server.server_port}/",
                    "--out", folder, "--gzip", "--concurrency", str(workers),
                ]
                peak = peak_rss(command, log, 45 * assets)
            finally:
                server.shutdown()
                thread.join()
        try:
            if len(digests) != assets or dict(digests).keys() != paths.keys():
                raise RuntimeError("expected exactly one complete download of each asset")
            verify(root, size, dict(digests))
        except RuntimeError as error:
            # Individual requests may fail even if the crawl exits successfully.
            raise download_error(log, str(error)) from None
        print(
            f"{assets} × {size // MIB} MiB decoded | {workers} worker(s) | "
            f"{peak:6.2f} MiB peak RSS | files and SQLite verified"
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--sizes", type=int, nargs="+", default=[1, 40], metavar="MiB")
    parser.add_argument("--assets", type=int, default=1, help="distinct downloads per run")
    parser.add_argument("--workers", type=int, default=1, help="archiver concurrency")
    args = parser.parse_args()
    if args.assets < 1 or args.workers < 1:
        parser.error("--assets and --workers must be positive")
    if any(not 1 <= size <= 47 for size in args.sizes):
        parser.error("each asset must be 1–47 MiB. Use --assets for larger totals.")
    try:
        for size in args.sizes:
            measure(args.binary.resolve(), size * MIB, args.assets, args.workers)
    except (RuntimeError, TimeoutError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
