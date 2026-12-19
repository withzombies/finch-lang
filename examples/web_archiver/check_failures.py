"""Run a compiled archiver against a local server and inspect failed downloads.

    python3 examples/web_archiver/check_failures.py /tmp/archiver

Requires Python 3.9+ on macOS or Linux. No public network access is needed.
Only the archiver child in the file-limit case gets a lower resource limit.
"""

import argparse
from contextlib import closing
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import os
from pathlib import Path
import random
import resource
import signal
import sqlite3
import subprocess
import sys
import tempfile
import threading


ASSET = "media/img.png"
MIB = 1 << 20
FAILURES = {
    "file-limit": "io error",
    "disconnect": "unexpected EOF",
    "oversize": "byte limit exceeded",
}


def handler(case, fetched):
    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if self.path == "/":
                body = f'<img src="/{ASSET}">'.encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/html")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if self.path != "/" + ASSET:
                self.send_error(404)
                return

            fetched.set()
            length = 50_000_001 if case == "oversize" else 2 * MIB
            self.send_response(200)
            self.send_header("Content-Type", "image/png")
            self.send_header("Content-Length", str(length))
            self.end_headers()

            # Use poorly compressible data to exercise both output files.
            remaining = MIB if case == "disconnect" else length
            source = random.Random(48301)
            try:
                while remaining:
                    count = min(remaining, 16_384)
                    self.wfile.write(source.randbytes(count))
                    remaining -= count
            except (BrokenPipeError, ConnectionResetError):
                # The client can stop reading as soon as a limit is reached.
                pass

    return Handler


def check(case, binary, root):
    fetched = threading.Event()
    with ThreadingHTTPServer(("127.0.0.1", 0), handler(case, fetched)) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}/"
            command = [binary, url, "--out", root, "--gzip", "--concurrency", "1"]
            if case == "file-limit":
                # A fresh interpreter sets the limit before exec. Changing
                # limits in the threaded server or in preexec_fn is unsafe.
                command[:0] = [sys.executable, __file__, "--limited-child"]
            result = subprocess.run(command, capture_output=True, text=True, timeout=60)
        finally:
            server.shutdown()
            thread.join()

    if not fetched.is_set() or result.returncode != 1:
        raise RuntimeError(f"{case} expected a failed asset download, got {result}")
    if ASSET not in result.stderr or FAILURES[case] not in result.stderr:
        raise RuntimeError(f"{case} unexpected diagnostic {result.stderr!r}")

    for path in root.rglob("*"):
        name = path.relative_to(root).as_posix()
        if name in (ASSET, ASSET + ".gz", "manifest.json") or path.name.startswith(".finch-"):
            raise RuntimeError(f"{case} left an incomplete publication at {name}")

    # Read-only mode avoids creating a new database if startup failed.
    uri = (root / "manifest.sqlite").as_uri() + "?mode=ro"
    with closing(sqlite3.connect(uri, uri=True)) as db:
        entry = db.execute(
            "SELECT 1 FROM archived_entries WHERE ok = 1 AND local_path = ?", (ASSET,)
        ).fetchone()
        if entry:
            raise RuntimeError(f"{case} recorded a successful download of {ASSET}")
    print(f"{case} passed")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--limited-child"]:
        # Return EFBIG at 512 KiB instead of terminating with SIGXFSZ.
        signal.signal(signal.SIGXFSZ, signal.SIG_IGN)
        limit = MIB // 2
        resource.setrlimit(resource.RLIMIT_FSIZE, (limit, limit))
        os.execv(sys.argv[2], sys.argv[2:])

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archiver", type=Path)
    args = parser.parse_args()
    for scenario in FAILURES:
        with tempfile.TemporaryDirectory() as directory:
            check(scenario, args.archiver.resolve(strict=True), Path(directory).resolve())
