"""Replay incomplete editor input through the compiler, without executing edited programs."""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from hashlib import sha256
from itertools import islice
import os
from pathlib import Path
import random
import re
import resource
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SEEDS = ROOT / "stress" / "edits"
REFERENCES = ROOT / "stress" / "stdlib" / "reference"
TOKEN = re.compile(r"\w+|->|=>|\.\.<|[^\s]")
REPLACEMENTS = ("let", "?", "}", "$", "=>", "0", "(", "π", "[", ":", "nil", "x", "{", "_")
INTERNAL = re.compile(
    r"panicked|internal (?:compiler |MIR )?error|stack overflow|MIR verification failed|"
    r"lowering (?:failed|error)|codegen error|code generation failed|"
    r"Cranelift IR verification failed|unimplemented|^error\[(?:E9|MIR)",
    re.IGNORECASE | re.MULTILINE,
)


def edits(source, rng, count, limit=None):
    """Model an unfinished line, a missing token, replacement, and copy/paste."""
    tokens = list(TOKEN.finditer(source))
    if not tokens:
        raise ValueError("An edit seed cannot be empty")
    locations = range(len(tokens))
    if limit is not None and limit < len(tokens):
        locations = sorted(rng.sample(locations, limit))
    for i in locations:
        token = tokens[i]
        before, after = source[:token.start()], source[token.end():]
        yield f"prefix-{i}", before
        yield f"delete-{i}", before + after
        yield f"replace-{i}", before + rng.choice(REPLACEMENTS) + after
    for i in range(count):
        target = rng.choice(tokens)
        first = rng.choice(tokens).start()
        last = rng.choice(tokens).end()
        excerpt = source[first:min(first + 40, max(last, first + 1))]
        yield f"paste-{i}", source[:target.start()] + excerpt + source[target.end():]


def cases(seeds, options):
    # A newly added seed should never affect the edits for an existing one.
    seen = set()
    for seed in seeds:
        source = seed.read_text(encoding="utf-8")
        if options.reference or options.programs:
            # Keep the original line numbering and spend edits on Finch code
            # instead of comment lines and pinned upstream links.
            source = re.sub(r"(?m)^[ \t]*//.*$", "", source)
        label = f"{seed.parent.name}-{seed.stem}" if options.programs else seed.stem
        yield label, source, True
        # An exhaustive run over the example programs can produce hundreds
        # of thousands of slightly different copies of multi-page files.
        seen.add(sha256(source.encode()).digest())
        rng = random.Random(f"{options.seed}/{seed.stem}")
        for kind, edit in edits(source, rng, options.pastes, options.tokens):
            key = sha256(edit.encode()).digest()
            if key not in seen:
                yield f"{label}-{kind}", edit, False
                seen.add(key)


def compile_one(compiler, path, optimized, timeout):
    command = [compiler, "dump-clif", path]
    if optimized:
        command.append("--release")
    try:
        run = subprocess.run(
            command, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=timeout
        )
    except subprocess.TimeoutExpired:
        return "timeout", f"Compilation exceeded {timeout} seconds"
    message = run.stderr.decode("utf-8", errors="replace")
    if INTERNAL.search(message):
        return "internal diagnostic", message
    if run.returncode == 0:
        return "compiled", message
    if run.returncode != 1:
        return f"exit {run.returncode}", message
    if not re.search(re.escape(path.name) + r":\d+:\d+", message):
        return "missing location", message
    return "rejected", message


def check(options, directory, case):
    label, source, original = case
    path = directory / f"{label}.finch"
    path.write_text(source, encoding="utf-8")
    state, message = compile_one(options.compiler, path, False, options.timeout)
    if state == "compiled":
        # A front-end rejection is independent of optimization. Every accepted
        # edit must also pass optimized MIR verification and native codegen.
        state, message = compile_one(options.compiler, path, True, options.timeout)
        if state != "compiled":
            state = f"optimized build: {state}"
    elif state == "rejected" and original:
        state = "rejected original"
    if state in ("compiled", "rejected"):
        path.unlink()
    else:
        path.with_suffix(".log").write_text(state + "\n" + message, encoding="utf-8")
        print(f"FAIL {label}: {state}\n{source}\n{message[:1024]}", file=sys.stderr, flush=True)
    return state


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--reference", action="store_true", help="edit public stdlib test clients")
    group.add_argument("--programs", action="store_true", help="edit standalone examples and stress programs")
    parser.add_argument("--case", help="file name of one seed without the .finch suffix")
    parser.add_argument("--tokens", type=int, help="sample at most this many token positions per file")
    parser.add_argument("--seed", default="finch-1")
    parser.add_argument("--pastes", type=int, default=250)
    parser.add_argument("--workers", type=int, default=min(4, os.cpu_count() or 1))
    parser.add_argument("--timeout", type=int, default=15)
    options = parser.parse_args()
    if not options.compiler.is_file():
        parser.error(f"build the compiler first: {options.compiler}")
    if min(options.workers, options.timeout) < 1 or options.pastes < 0:
        parser.error("positive workers and timeout, nonnegative paste count required")
    if options.tokens is not None and options.tokens < 0:
        parser.error("token count must be nonnegative")
    if options.programs:
        seeds = sorted(p for folder in ("examples", "stress") for p in (ROOT / folder).glob("*.finch"))
    else:
        seeds = sorted((REFERENCES if options.reference else SEEDS).glob("*.finch"))
    if options.case is not None:
        seeds = [p for p in seeds if p.stem == options.case]
    if not seeds:
        parser.error("no matching Finch programs")
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    target = ROOT / "target" / "compiler-edits"
    target.mkdir(parents=True, exist_ok=True)
    work = Path(tempfile.mkdtemp(dir=target))
    print(f"Checking {len(seeds)} source programs and edits with seed {options.seed}", flush=True)
    outcomes = Counter()
    inputs = cases(seeds, options)
    with ThreadPoolExecutor(max_workers=options.workers) as pool:
        # Python 3.9 eagerly submits the entire iterable passed to map().
        # Bound the number of edited source strings in memory at once.
        while batch := list(islice(inputs, 32 * options.workers)):
            outcomes.update(pool.map(lambda c: check(options, work, c), batch))
    print(f"{sum(outcomes.values())} inputs: {dict(sorted(outcomes.items()))}")
    if set(outcomes) - {"compiled", "rejected"}:
        print(f"Failing programs and diagnostics saved in {work}", file=sys.stderr)
        return 1
    work.rmdir()
    return 0


if __name__ == "__main__":
    sys.exit(main())
