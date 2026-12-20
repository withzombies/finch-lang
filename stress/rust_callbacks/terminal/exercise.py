"""Run the real Finch Agent input adapter without a provider or a user terminal."""

import argparse
import fcntl
import os
from pathlib import Path
import pty
import select
import signal
import struct
import termios
import time


def exercise(program):
    child, tty = pty.fork()
    if child == 0:
        fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack("HHHH", 32, 110, 0, 0))
        os.execv(program, [str(program)])

    deadline = time.monotonic() + 5
    output = bytearray()
    exited = False

    offset = 0

    def wait_for(text):
        nonlocal offset
        while time.monotonic() < deadline:
            pos = output.find(text, offset)
            if pos != -1:
                offset = pos + len(text)
                return
            if not select.select([tty], [], [], 0.05)[0]:
                continue
            data = os.read(tty, 8192)
            if not data:
                break
            output.extend(data)
        raise AssertionError(f"Missing {text!r}, last output {output[-500:]!r}")

    try:
        wait_for(b"WaitingForTimeout")
        # No key until the idle read has timed out and a new read has started.
        wait_for(b"ReadyForInput")
        os.write(tty, b"hello\ry")
        wait_for(b"DiscardQueuedKey")
        # The marker can reach this PTY while the frame is still being
        # drawn. Give the reader time to finish its first queue drain.
        time.sleep(0.03)
        # A stale Y and a pasted Y must both be ignored. Enter denies.
        os.write(tty, b"\x1b[200~Y\x1b[201~\r")
        wait_for(b"FreshApproval")
        time.sleep(0.03)
        os.write(tty, b"y\r")
        wait_for(b"ClosingSession")
        os.write(tty, b"\x04")
        wait_for(b"terminal restored")
        assert b"\x1b[?1049l" in output, "alternate screen still active"
        assert b"\x1b[?2004l" in output, "bracketed paste still active"
        while time.monotonic() < deadline:
            pid, status = os.waitpid(child, os.WNOHANG)
            if pid == child:
                exited = True
                assert status == 0, status
                return
            time.sleep(0.01)
        raise TimeoutError("screen shutdown")
    finally:
        if not exited:
            try:
                os.kill(child, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(child, 0)
        os.close(tty)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--runs", type=int, default=1)
    args = parser.parse_args()
    profile = "release" if args.release else "debug"
    binary = Path(__file__).parent / "target" / profile / "terminal"
    for _ in range(args.runs):
        exercise(binary)
    print(f"{args.runs} {profile} terminal sessions passed")
