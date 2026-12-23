#!/usr/bin/env python3
"""Compare http.MultipartReader with the parser in Python's email package.

Without options: read generated forms, valid and broken, and check that the
memory does not grow with the size of a file. With --speed, only measure how
long the worst input takes. That needs a quiet machine.
"""

import argparse
from email import policy
from email.parser import BytesParser
import hashlib
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
NAMES = ["title", "photo", "π", "🐦 bird", "a;b=c", "", "x" * 300]


def random_data(rng, boundary):
    near = b"\r\n--" + boundary.encode()
    pieces = [b"\r", b"\n", b"\r\n", b"-", b"--", near[:-1], near[2:], b"\0", b"\xff", b"bird"]
    if rng.random() < 0.2:
        return rng.randbytes(rng.choice((1, 16383, 16384, 16385, 70000)))
    # The email package takes a boundary after a lone CR or LF as well, and Finch
    # refuses data that contains the whole boundary line. Forms may have neither.
    while True:
        data = b"".join(rng.choices(pieces, k=rng.randrange(40)))
        text = b"\n" + data.replace(b"\r", b"\n")
        if b"\n--" + boundary.encode() not in text:
            return data


def generate(rng):
    """One valid form as (boundary, body, what the names and types are)."""
    letters = "abcXYZ019'()+_,-./:=?"
    boundary = "".join(rng.choices(letters, k=rng.randrange(1, 71)))
    body = b"".join(rng.choices([b"before", b"\r\n", b"-", b" "], k=rng.randrange(5)))
    body = body + b"\r\n" if body else body
    known = []
    for _ in range(rng.randrange(6)):
        name, given = rng.choice(NAMES), rng.choice([None, *NAMES])
        media = rng.choice([None, "image/png", "text/plain; charset=utf-8"])
        words = f'Content-Disposition: form-data; name="{name}"'
        if given is not None:
            words += f'; filename="{given}"'
        lines = [words] + ([f"content-type:{media}"] if media else []) + ["X-Other: 1"]
        rng.shuffle(lines)
        head = "\r\n".join(lines).encode()
        body += b"--" + boundary.encode() + b"\r\n" + head + b"\r\n\r\n"
        body += random_data(rng, boundary) + b"\r\n"
        known.append((name, given, media))
    end = rng.choice([b"", b"\r\n", b"\r\nafter\r\n"])
    return boundary, body + b"--" + boundary.encode() + b"--" + end, known


def expected(boundary, body, known):
    """The data comes from the email package, and the names from the generator."""
    head = f'Content-Type: multipart/form-data; boundary="{boundary}"\r\n\r\n'.encode()
    message = BytesParser(policy=policy.compat32).parsebytes(head + body)
    parts = message.get_payload() if known else []
    assert len(parts) == len(known), (boundary, body)
    words = []
    for part, names in zip(parts, known):
        fields = ["-" if n is None else "x" + n.encode().hex() for n in names]
        data = part.get_payload(decode=True)
        words.append(",".join([*fields, hashlib.sha256(data).hexdigest()]))
    return words + ["end"]


def breakage(rng, boundary, body):
    """Remove the last boundary, so that no reader may call the form complete."""
    end = body.rindex(b"--" + boundary.encode() + b"--")
    return body[: rng.randrange(end + len(boundary) + 3)]


def compare(exe, folder, count, seed):
    rng = random.Random(seed)
    want = []
    for number in range(count):
        boundary, body, known = generate(rng)
        if number % 4 == 3:
            body = breakage(rng, boundary, body)
            want.append(None)
        else:
            want.append(expected(boundary, body, known))
        (folder / str(number)).write_bytes(boundary.encode() + b"\n" + body)
    out = subprocess.run([exe, "check", folder, str(count)], check=True, capture_output=True, text=True)
    lines = out.stdout.splitlines()
    assert len(lines) == count
    for number, (line, words) in enumerate(zip(lines, want)):
        got = line.split(" ")[1:]
        good = got[-1] == "error" if words is None else got == words
        if not good:
            sys.exit(f"form {number} of seed {seed} differs\nFinch: {got}\nPython: {words}")
    broken = want.count(None)
    print(f"{count - broken} forms agree, {broken} incomplete forms were refused")


def stream(exe, kind, mebibytes):
    """Seconds of processor time, and the peak memory of this one process."""
    child = subprocess.Popen([exe, "stream", kind, str(mebibytes)], stdout=subprocess.DEVNULL)
    _, status, usage = os.wait4(child.pid, 0)
    child.returncode = os.waitstatus_to_exitcode(status)
    assert child.returncode == 0, (kind, child.returncode)
    scale = 1 if sys.platform == "darwin" else 1024
    return usage.ru_utime, usage.ru_maxrss * scale


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--finchc", default=ROOT / "target/release/finchc", type=Path)
    parser.add_argument("--runtime-lib", default=ROOT / "target/release/libfinch_rt.a", type=Path)
    parser.add_argument("--count", default=2000, type=int)
    parser.add_argument("--seed", default=20261223, type=int)
    parser.add_argument("--mebibytes", default=1024, type=int)
    parser.add_argument("--speed", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as name:
        folder = Path(name)
        exe = folder / "forms"
        source = ROOT / "stress/stdlib/forms.finch"
        build = [args.finchc, "build", source, "--release", "--runtime-lib", args.runtime_lib, "-o", exe]
        subprocess.run(build, check=True, stdout=subprocess.DEVNULL)
        if args.speed:
            kinds = ("zeros", "text", "returns", "lines", "nearly")
            best = {k: min(stream(exe, k, args.mebibytes)[0] for _ in range(5)) for k in kinds}
            for kind, seconds in best.items():
                print(f"{kind:8} {seconds:6.3f} s, {seconds / best['zeros']:.2f} times zeros")
            sys.exit(0 if max(best.values()) <= 4 * best["zeros"] else "the worst input takes too long")
        compare(exe, folder, args.count, args.seed)
        small = stream(exe, "text", 1)[1]
        large = max(stream(exe, k, args.mebibytes)[1] for k in ("text", "nearly"))
        print(f"peak memory: {small >> 10} KiB for 1 MiB, {large >> 10} KiB for {args.mebibytes} MiB")
        if large > small + (4 << 20):
            sys.exit("the memory grows with the size of the form")


if __name__ == "__main__":
    main()
