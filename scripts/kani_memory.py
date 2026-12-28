#!/usr/bin/env python3
"""Run a Kani command and stop each proof that takes too much memory.

usage: kani_memory.py [--limit GB] [--peaks FILE] -- COMMAND...

A proof with too large a model can take all memory of the machine, and then the
system stops other programs. This looks at the solvers (cbmc) that COMMAND started,
twice a second, and stops one above the limit. Kani then reports a failure, and this
command names the proof and fails too. Give that proof a smaller model.
FILE gets one line for each proof: its largest memory in MB and its name.
"""
import argparse
import os
import re
import signal
import subprocess
import sys
import threading

LIMIT = float(os.environ.get("FINCH_KANI_MEMORY_GB", "8"))
SOLVERS = {"cbmc", "goto-instrument", "goto-cc", "cadical", "kissat", "minisat"}


def processes():
    """Parent, memory in KB and command line of every process, by its number."""
    text = subprocess.run(["ps", "-axo", "pid=,ppid=,rss=,args="], capture_output=True, text=True, errors="replace").stdout
    found = {}
    for line in text.splitlines():
        words = line.split(None, 3)
        if len(words) == 4:
            found[int(words[0])] = (int(words[1]), int(words[2]), words[3])
    return found


def solvers(found, root):
    """The solvers that `root` started, directly or not."""
    for pid, (parent, memory, args) in found.items():
        if os.path.basename(args.split()[0]) not in SOLVERS:
            continue
        while parent != root and parent in found:
            parent = found[parent][0]
        if parent == root:
            yield pid, memory, args


def proof_name(args):
    """`proof_a` from a symbol such as `..9scheduler7proof_a.out`."""
    name = "a proof without a known name"
    # The hash of the crate can look like a length too, so the last one counts.
    for length, rest in re.findall(r"(?=(\d+)([A-Za-z_]\w*)\.\w+)", args):
        if any(int(length[start:]) == len(rest) for start in range(len(length))):
            name = rest
    return name


class Watch:
    def __init__(self, root, limit):
        self.root, self.limit = root, limit
        self.peaks, self.stopped = {}, set()

    def look(self):
        for pid, memory, args in solvers(processes(), self.root):
            name = proof_name(args)
            self.peaks[name] = max(self.peaks.get(name, 0), memory // 1024)
            if memory > self.limit * 1024 * 1024 and name not in self.stopped:
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    continue
                self.stopped.add(name)
                print(f"{name} took more than {self.limit:g} GB of memory and was stopped. "
                      "Give it a smaller model.", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--limit", type=float, default=LIMIT)
    parser.add_argument("--peaks")
    parser.add_argument("command", nargs="+")
    options = parser.parse_args()
    if not options.limit > 0:
        parser.error("--limit must be positive")
    child = subprocess.Popen(options.command)
    watch, done = Watch(child.pid, options.limit), threading.Event()

    def loop():
        while not done.wait(0.5):
            watch.look()

    thread = threading.Thread(target=loop)
    thread.start()
    try:
        code = child.wait()
    except BaseException:
        child.terminate()
        raise
    finally:
        done.set()
        thread.join()
    if options.peaks:
        with open(options.peaks, "a", encoding="utf-8") as out:
            for name, peak in sorted(watch.peaks.items(), key=lambda item: -item[1]):
                out.write(f"{peak}\t{name}\n")
    if code < 0:
        code = 128 - code
    return code or (1 if watch.stopped else 0)


if __name__ == "__main__":
    sys.exit(main())
