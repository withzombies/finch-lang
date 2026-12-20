"""Run the real Finch Agent in an offline PTY and exercise local background jobs."""

import argparse
import errno
import fcntl
import os
from pathlib import Path
import pty
import re
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import termios
import time


ROWS, COLUMNS = 52, 144


# Use the same isolated process for both the network check and the exec.
# A lost leading slash would otherwise turn a local command into a model request.
def isolated_command(program):
    child = [sys.executable, "-I", "-S", str(Path(__file__).resolve()), "--child", str(program)]
    if sys.platform == "darwin":
        return ["/usr/bin/sandbox-exec", "-p", "(version 1)(allow default)(deny network*)", *child]
    unshare = shutil.which("unshare")
    if sys.platform == "linux" and unshare:
        return [unshare, "--map-current-user", "--net", *child]
    raise RuntimeError("Cannot isolate network access. Refusing to start Finch Agent.")


def start_isolated(program):
    if sys.platform == "darwin":
        for family, host in [(socket.AF_INET, "127.0.0.1"), (socket.AF_INET6, "::1")]:
            try:
                with socket.socket(family) as probe:
                    probe.bind((host, 0))
            except PermissionError:
                continue
            raise RuntimeError("Network sandbox missing. Refusing to start Finch Agent.")
    elif socket.if_nameindex() != [(1, "lo")]:
        raise RuntimeError("Expected a private network namespace with only loopback.")
    fcntl.ioctl(0, termios.TIOCSCTTY, 0)
    os.execv(program, [program, "."])


# A file gate controls exactly when the command finishes. It cannot race the
# keyboard. The timeout also bounds its lifetime if the PTY test itself fails.
WORKER = """\
import os, sys, time
from pathlib import Path
name = sys.argv[1]
assert sys.argv[2:] == ["two words", "$HOME"]
assert "OPENROUTER_API_KEY" not in os.environ
Path(name).write_text(str(os.getpid()))
deadline = time.monotonic() + 15
while not Path("release-" + name).exists():
    if time.monotonic() > deadline:
        sys.exit(1)
    time.sleep(0.01)
print("local-stdout-" + name)
print("local-stderr-" + name, file=sys.stderr)
"""


def visible(raw):
    # Ratatui redraws changed cells only. Reconstruct the ASCII test lines
    # from absolute cursor positions, ignoring color and visibility settings.
    text = re.sub(r"\x1b\[[0-9;?]*[mhl]", "", raw.decode("utf-8", "replace"))
    rows = {}
    for row, column, value in re.findall(r"\x1b\[(\d+);(\d+)H([^\x1b]+)", text):
        cells = rows.setdefault(int(row), [" "] * COLUMNS)
        start = int(column) - 1
        cells[start:start + len(value)] = value
    return "\n".join(" ".join("".join(rows[row]).split()) for row in sorted(rows))


class Agent:
    def __init__(self, child, tty, directory):
        self.child = child
        self.tty = tty
        self.directory = directory
        self.output = bytearray()
        self.screen = ""

    def receive(self):
        if not select.select([self.tty], [], [], 0.05)[0]:
            return self.child.poll() is None
        try:
            data = os.read(self.tty, 8192)
        except OSError as error:
            # Linux reports EIO when a PTY loses the last slave descriptor.
            if error.errno == errno.EIO:
                return False
            raise
        self.output.extend(data)
        return bool(data)

    def wait_for(self, text):
        deadline = time.monotonic() + 6
        while time.monotonic() < deadline:
            if text in self.screen:
                return
            if not self.receive():
                break
            self.screen = visible(self.output)
            if "Asking OpenRouter" in self.screen or "Send output to OpenRouter?" in self.screen:
                raise AssertionError("A local command reached the provider flow")
        raise AssertionError(f"Missing {text!r} on screen:\n{self.screen or self.output[-600:]}")

    def edit(self, command):
        # Never send Enter until the entire local command, including its
        # leading slash, is visible inside the prompt.
        os.write(self.tty, b"\x1b[200~" + command.encode() + b"\x1b[201~")
        self.wait_for(f"› {command}▋")

    def submit(self, command):
        self.edit(command)
        os.write(self.tty, b"\r")

    def review(self, name):
        # An unquoted $HOME would expand if /bg passed this line to a shell.
        self.submit(f"/bg ./python -I -S fixture.py {name} 'two words' $HOME")
        self.wait_for("Allow? [y/N] then Enter")
        assert "Run this command?" in self.screen
        assert "Program and literal arguments" in self.screen
        assert '"two words"\n"$HOME"' in self.screen
        marker = self.directory / name
        assert not marker.exists(), "command ran before approval"
        # Match exercise.py. The approval screen drains old keys once after drawing.
        time.sleep(0.03)
        return marker

    def launch(self, name, number):
        marker = self.review(name)
        os.write(self.tty, b"y")
        self.wait_for("Enter to allow, Esc to deny")
        assert not marker.exists(), "command started before Enter"
        os.write(self.tty, b"\r")
        self.wait_for(f"Started command #{number}.")
        deadline = time.monotonic() + 4
        while time.monotonic() < deadline:
            if marker.exists() and marker.stat().st_size:
                return int(marker.read_text())
            time.sleep(0.01)
        raise AssertionError(f"Approved command did not start:\n{self.screen}")


def exercise_jobs(agent):
    agent.wait_for("Enter send")
    assert not termios.tcgetattr(agent.tty)[3] & (termios.ECHO | termios.ICANON)
    agent.launch("first", 1)
    agent.submit("/jobs")
    agent.wait_for("#1 Command #1 · running")

    # Leave an edit in place. From here until the notification, no key or
    # resize can wake the terminal. Only the worker can interrupt its read.
    agent.edit("/result 1")
    (agent.directory / "release-first").touch()
    agent.wait_for("Finished locally. Use /result 1 to see output.")
    assert "› /result 1▋" in agent.screen, "completion erased the pending edit"
    for stream in ["stdout", "stderr"]:
        assert f"local-{stream}-first" not in agent.screen, "output appeared before /result"
    os.write(agent.tty, b"\r")
    agent.wait_for("local-stderr-first")
    assert "Exit status 0" in agent.screen and "local-stdout-first" in agent.screen

    pid = agent.launch("second", 2)
    agent.submit("/cancel 2")
    agent.wait_for("Cancellation requested for #2.")
    agent.submit("/jobs")
    agent.wait_for("#2 Command #2 · cancelled")
    assert "#1 Command #1 · done" in agent.screen

    # The UI can report cancellation before the worker has reaped its child.
    deadline = time.monotonic() + 4
    while time.monotonic() < deadline:
        try:
            os.kill(pid, 0)
        except ProcessLookupError:
            break
        time.sleep(0.01)
    else:
        raise AssertionError("The cancelled command still exists")

    # A mistimed slash must not dismiss a review and send its suffix as a
    # prompt. Nor should the first character of "yes" approve a command.
    for i, answer in enumerate([b"/result 1\r", b"yes\r", b"\x1b[200~y\x1b[201~\r"], 1):
        marker = agent.review(f"denied-{i}")
        os.write(agent.tty, answer)
        agent.wait_for("The user declined.")
        agent.wait_for("› ▋")
        assert agent.screen.count("The user declined.") == i
        assert not marker.exists(), "an unrelated line approved a command"
    agent.submit("/quit")


def exercise(program):
    with tempfile.TemporaryDirectory(prefix="finch-agent-") as tmp:
        directory = Path(tmp)
        # Keep the command fully visible even with a long interpreter path.
        (directory / "python").symlink_to(sys.executable)
        (directory / "fixture.py").write_text(WORKER)
        env = {
            "PATH": os.defpath, "HOME": tmp, "TMPDIR": tmp, "TERM": "xterm-256color",
            "OPENROUTER_API_KEY": "local-only", "OPENROUTER_MODEL": "fixture",
        }
        master, slave = pty.openpty()
        child = None
        try:
            fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLUMNS, 0, 0))
            original = termios.tcgetattr(master)
            child = subprocess.Popen(
                isolated_command(program), start_new_session=True, env=env, cwd=tmp,
                stdin=slave, stdout=slave, stderr=slave,
            )
            os.close(slave)
            slave = None
            agent = Agent(child, master, directory)
            exercise_jobs(agent)
            # Read through the terminal restore before waiting. On macOS
            # closing a controlling PTY can block until output is drained.
            deadline = time.monotonic() + 5
            while time.monotonic() < deadline and agent.receive():
                if b"\x1b[?1049l" in agent.output:
                    break
            assert b"\x1b[?1049l" in agent.output, "alternate screen still active"
            assert b"\x1b[?2004l" in agent.output, "bracketed paste still active"
            assert termios.tcgetattr(master) == original, "terminal settings changed"
            status = child.wait(timeout=5)
            assert status == 0, f"Finch Agent exited with status {status}"
        finally:
            if slave is not None:
                os.close(slave)
            os.close(master)
            if child is not None and child.poll() is None:
                (directory / "release-first").touch()
                (directory / "release-second").touch()
                child.kill()
                child.wait(timeout=3)


if __name__ == "__main__":
    if len(sys.argv) == 3 and sys.argv[1] == "--child":
        start_isolated(sys.argv[2])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true")
    parser.add_argument("--runs", type=int, default=1)
    parser.add_argument("--binary", type=Path)
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")
    if not __debug__:
        parser.error("Run without Python's -O flag so every check is enabled")
    profile = "release" if args.release else "debug"
    default = Path(__file__).resolve().parents[3] / "examples/finch_agent/target" / profile / "finch_agent"
    binary = (args.binary or default).resolve(strict=True)
    for _ in range(args.runs):
        exercise(binary)
    print(f"{args.runs} {profile} Finch Agent sessions passed")
