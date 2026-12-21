"""Keep DTrace separate from other instrumented runs on the same Mac."""

from contextlib import contextmanager
import fcntl
from pathlib import Path
import sys


def lock_path():
    # A remote profile runs in a new temporary directory for every command.
    # Use the same file across checkouts and SSH sessions. Never unlink a
    # live lock file, which would let another process lock a different inode.
    folder = Path.home() / "Library" / "Caches" / "finch"
    folder.mkdir(parents=True, exist_ok=True)
    return folder / "runtime-checks.lock"


def acquire(fd, *, tracing):
    mode = fcntl.LOCK_EX if tracing else fcntl.LOCK_SH
    try:
        fcntl.flock(fd, mode | fcntl.LOCK_NB)
    except BlockingIOError:
        if tracing:
            raise SystemExit("DTrace needs a separate run. Another Finch trace or safety check is active.")
        raise SystemExit("A Finch DTrace run is active. Run this safety check after tracing ends.")


@contextmanager
def macos_run(*, tracing=False):
    if sys.platform != "darwin":
        yield
        return
    with lock_path().open("a") as handle:
        acquire(handle.fileno(), tracing=tracing)
        yield


if __name__ == "__main__":
    # Bash owns the open descriptor for the lifetime of the safety suite.
    if sys.argv[1:] == ["path"]:
        print(lock_path())
    elif sys.argv[1:] == ["share"]:
        acquire(sys.stdin.fileno(), tracing=False)
    else:
        sys.exit("Expected path or share")
