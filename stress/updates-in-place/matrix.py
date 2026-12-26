#!/usr/bin/env python3
"""Instructions for one step of a library method, at two sizes. A step that works
in place costs the same at both. usage: matrix.py FINCHC RT [--only SUBSTR] [--debug]"""
import subprocess, sys, tempfile, re, os, argparse
from concurrent.futures import ThreadPoolExecutor
p = argparse.ArgumentParser(); p.add_argument("finchc"); p.add_argument("rt"); p.add_argument("--only", default="")
p.add_argument("--debug", action="store_true"); p.add_argument("--sites", action="store_true"); a = p.parse_args()
here = os.path.dirname(os.path.abspath(__file__))
lib = open(f"{here}/containers.finch").read()
VAL = {"Int": "i", "String": 'f"value {i}"', "Item": "Item(n: i)", "Noisy": "Noisy(n: i)"}
NOISY = "let drops = Atomic(0)\nclass Noisy { let n: Int }\nimpl Drop for Noisy { func drop() { _ = drops.add(1) } }\nimpl Ranked for Noisy { func rank() -> Int { self.n } }\n"
ROUNDS = 400
def bag(m, extra=""):  # setup, step, reading
    return ("var x: Bag<T> = Bag(items: [])", "x = x.one(VAL)", f"x = x.{m}(VAL{extra})", "x.items.count")
def bagr(m):
    return ("var x: Bag<T> = Bag(items: [])", "x = x.one(VAL)", f"if case let .ok(y) = x.{m}(VAL, i) {{ x = y }}", "x.items.count")
def bagq(m):
    return ("var x: Bag<T> = Bag(items: [])", "x = x.one(VAL)", "if i == START { if case let .ok(y) = many(x, START, END) { x = y } }", "x.items.count",
      f"func many(_ b: Bag<T>, _ from: Int, _ to: Int) -> Result<Bag<T>, String> {{\n var x = b\n for i in from..<to {{ x = x.{m}(VAL, i)? }}\n return .ok(x) }}", "")
CASES = {
 "one expression": bag("one"), "several statements": bag("several"), "through a variable": bag("variable"),
 "branches": bag("branches"), "loop": bag("looped"), "early return": bag("early"),
 "? before the change": bagr("failing"), "? after the change": bagr("failingLate"),
 "x = x.m()? before": bagq("failing"), "x = x.m()? after": bagq("failingLate"),
 "a wait inside": bag("waiting"), "calls two others": bag("helper"),
 "deque append": ("var x: Deque<T> = Deque()", "x = x.appending(VAL)", "x = x.appending(VAL)", "x.count"),
 "deque append+remove": ("var x: Deque<T> = Deque()", "x = x.appending(VAL)", "x = x.appending(VAL)\n        x = x.removingFirst()", "x.count"),
 "heap add": ("var x: Heap<T> = Heap()", "x = x.adding(VAL)", "x = x.adding(VAL)", "x.items.count"),
 "heap add+remove": ("var x: Heap<T> = Heap()", "x = x.adding(VAL)", "x = x.adding(VAL)\n        x = x.removingFirst()", "x.items.count"),
 "ordered insert": ("var x: Ordered<Int, T> = Ordered()", "x = x.inserting(VAL, forKey: i)", "x = x.inserting(VAL, forKey: i)", "x.entries.count"),
 "ordered replace": ("var x: Ordered<Int, T> = Ordered()", "x = x.inserting(VAL, forKey: i)", "x = x.inserting(VAL, forKey: i % 7)", "x.entries.count"),
 "ordered list grow": ("var x: Ordered<Int, [T]> = Ordered()\n    x = x.inserting([], forKey: 1)", "x = x.inserting((x.get(1) ?? []).appending(VAL), forKey: 1)", "x = x.inserting((x.get(1) ?? []).appending(VAL), forKey: 1)", "x.entries.count"),
 "default insert": ("var x: Defaulting<Int, [T]> = Defaulting(fallback: [])", "x = x.inserting([VAL], forKey: i)", "x = x.inserting([VAL], forKey: i)", "x.map.count"),
 "default list grow": ("var x: Defaulting<Int, [T]> = Defaulting(fallback: [])", "x = x.inserting(x.get(1).appending(VAL), forKey: 1)", "x = x.inserting(x.get(1).appending(VAL), forKey: 1)", "x.map.count"),
 "default updating, inside": ("var x: Defaulting<Int, [T]> = Defaulting(fallback: [])", "x = x.updatingInside(1) { v in v.appending(VAL) }", "x = x.updatingInside(1) { v in v.appending(VAL) }", "x.map.count"),
 "ordered updating, inside": ("var x: Ordered<Int, [T]> = Ordered()", "x = x.updating(1, []) { v in v.appending(VAL) }", "x = x.updating(1, []) { v in v.appending(VAL) }", "x.entries.count"),
 "ordered updating, read too early": ("var x: Ordered<Int, [T]> = Ordered()", "x = x.updatingEarly(1, []) { v in v.appending(VAL) }", "x = x.updatingEarly(1, []) { v in v.appending(VAL) }", "x.entries.count"),
 "default updating": ("var x: Defaulting<Int, [T]> = Defaulting(fallback: [])", "x = x.updating(1) { v in v.appending(VAL) }", "x = x.updating(1) { v in v.appending(VAL) }", "x.map.count"),
}
if a.sites:
    m = "several"
    CASES = {}
    for name, (cls, setup, place, site) in {
      "local": ("", "", "x", "x = x.M(VAL)"),
      "class field": ("class Box { var x: Bag<T> }", "let b = Box(x: x)", "b.x", "b.x = b.x.M(VAL)"),
      "array element": ("", "var b = [x]\n    x = Bag(items: [])", "b[0]", "b[0] = b[0].M(VAL)"),
      "dictionary entry": ("", "var b = [1: x]\n    x = Bag(items: [])", "(b[1] ?? Bag(items: []))", "b[1] = (b[1] ?? Bag(items: [])).M(VAL)"),
      "mutex": ("", "let b = Mutex(x)\n    x = Bag(items: [])", "b.read()", "_ = b.withLock { v in (v.M(VAL), 0) }"),
      "struct field": ("struct Out { let x: Bag<T>; let y: Int }\nimpl Out { func push(_ v: T) -> Out { self.copy(x: self.x.M(v)) } }", "var b = Out(x: x, y: 1)\n    x = Bag(items: [])", "b.x", "b = b.push(VAL)"),
      "actor field": ("actor Act { var x: Bag<T> }\nimpl Act { func push(_ v: T) { self.x = self.x.M(v) }\n func count() -> Int { self.x.items.count } }", "let b = Act(x: x)\n    x = Bag(items: [])", "ACT", "b.push(VAL)"),
    }.items():
        for shape in ("one", "several", "variable", "branches", "looped"):
            CASES[f"{name} / {shape}"] = ("var x: Bag<T> = Bag(items: [])", "x = x.one(VAL)", site.replace("M", shape), "b.count()" if place == "ACT" else place + ".items.count", cls.replace(".M(", f".{shape}("), setup)
def program(case, ty, size, rounds):
    setup, fill, step, read, *more = case
    cls, mid = more if more else ("", "")
    extra = NOISY if ty == "Noisy" else ""
    text = f"import tasks\n{lib}\n{extra}{cls}\nfunc main() {{\n    {setup}\n    for i in 0..<{size} {{ {fill} }}\n    {mid}\n    for i in {size}..<{size+rounds} {{\n        {step}\n    }}\n    print({read})\n}}\n"
    text = re.sub(r"\bSTART\b", str(size), re.sub(r"\bEND\b", str(size + rounds), text))
    text = re.sub(r"\bVAL\b", lambda _: VAL[ty], text)
    return re.sub(r"<T>( \{ func push)", r"<T>\1", text) if not cls else text
def concrete(text, ty):
    # T outside of the library stands for the element type.
    head, tail = text[:len("import tasks\n")+len(lib)], text[len("import tasks\n")+len(lib):]
    return head + re.sub(r"\bT\b", ty, tail)
def run(job):
    name, ty, size, rounds, d = job
    base = re.sub(r"\W+", "_", f"{name}_{ty}_{size}_{rounds}")
    src = f"{d}/{base}.finch"; open(src, "w").write(concrete(program(CASES[name], ty, size, rounds), ty))
    b = subprocess.run([a.finchc, "build", src, "-o", f"{d}/{base}", "--no-cache", "--runtime-lib", a.rt] + ([] if a.debug else ["--release"]), capture_output=True, text=True, stdin=subprocess.DEVNULL)
    if b.returncode: return (name, ty, size, rounds), b.stderr[-1500:] + b.stdout[-500:]
    best = None
    for _ in range(3):
        r = subprocess.run(["/usr/bin/time", "-l", f"{d}/{base}"], capture_output=True, text=True, stdin=subprocess.DEVNULL)
        if r.returncode: return (name, ty, size, rounds), r.stderr[-600:]
        n = int(re.search(r"(\d+)\s+instructions retired", r.stderr)[1]); best = n if best is None else min(best, n)
    return (name, ty, size, rounds), best
with tempfile.TemporaryDirectory() as d:
    names = [n for n in CASES if a.only in n]
    jobs = [(n, t, s, r, d) for n in names for t in VAL for s in (1000, 8000) for r in (1, 1 + ROUNDS)]
    with ThreadPoolExecutor(8) as ex: got = dict(ex.map(run, jobs))
print(f"| {'':34} | " + " | ".join(f"{t:>14}" for t in VAL) + " |\n| --- | --- | --- | --- | --- |")
bad = set()
for n in names:
    cells = []
    for t in VAL:
        v = [got[n, t, s, r] for s in (1000, 8000) for r in (1, 1 + ROUNDS)]
        e = [x for x in v if isinstance(x, str)]
        if e: cells.append("error"); bad.add(n + ": " + e[0]); continue
        lo, hi = (v[1] - v[0]) / ROUNDS, (v[3] - v[2]) / ROUNDS
        cells.append(f"{lo/1000:.1f} -> {hi/1000:.1f}" + (" COPY" if hi > 2.5 * lo and hi > 6000 else ""))
    print(f"| {n:34} | " + " | ".join(f"{c:>14}" for c in cells) + " |")
for b in bad: print(b)
