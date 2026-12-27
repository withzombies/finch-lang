#!/usr/bin/env python3
"""Instructions for one change of a collection in a field, at two sizes.

A change that works in place costs the same at both. Each native and each
library collection is a field of a class, of an actor, of a struct in a class,
and in a mutex, with numbers, texts, objects and objects with `drop`.

    fields.py FINCHC RUNTIME COUNTER [--debug]

COUNTER is a command that prints the instructions of a program as its last
number, such as `perf stat -e instructions:u -x,` or a small program for it.
"""
import argparse, re, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor

p = argparse.ArgumentParser()
p.add_argument("finchc"); p.add_argument("rt"); p.add_argument("counter"); p.add_argument("--debug", action="store_true")
a = p.parse_args()
# No storage grows between these sizes and 400 changes later.
SIZES, ROUNDS = (4200, 8400), 400
ITEMS = {"Int": ("Int", "i"), "String": ("String", 'f"value {i}"'), "Object": ("Item", "Item(n: i)"), "Drop": ("Noisy", "Noisy(n: i)")}
HEAD = """import collections
let ended = Atomic(0)
class Item { let n: Int }
class Noisy { let n: Int }
impl Drop for Noisy { func drop() { _ = ended.add(1) } }
struct Job { let n: Int; let item: T }
impl Equatable for Job { func equals(_ other: Job) -> Bool { self.n == other.n } }
impl Comparable for Job { func compare(to other: Job) -> Ordering { self.n.compare(to: other.n) } }
"""
# The type, one change that adds, and the changes to measure.
KINDS = {
    "array": ("[T]", "[]", "X = X.appending(V)", {"append": "X = X.appending(V)", "+=": "X += [V]", "element": "X[i % 9] = V", "remove": "X = X.appending(V).removingLast()"}),
    "dictionary": ("[Int: T]", "[:]", "X[i] = V", {"entry": "X[i] = V", "old entry": "X[i % 9] = V", "remove": "X[i] = V\n X = X.removing(i)"}),
    "lists": ("[Int: [T]]", "[:]", "X[1] = (X[1] ?? []) + [V]", {"grow": "X[1] = (X[1] ?? []) + [V]", "updating": "X = X.updating(1) { v in (v ?? []).appending(V) }"}),
    "Deque": ("collections.Deque<T>", "collections.Deque()", "X = X.appending(V)", {"append": "X = X.appending(V)", "queue": "X = X.appending(V)\n X = X.removingFirst()", "chain": "X = X.appending(V).removingFirst()", "drop": "X = X.appending(V)\n X = X.dropFirst(1)", "element": "X[i % 9] = V", "+=": "X += [V]"}),
    "OrderedDict": ("collections.OrderedDict<Int, T>", "collections.OrderedDict()", "X[i] = V", {"entry": "X[i] = V", "old entry": "X[i % 9] = V", "inserting": "X = X.inserting(V, forKey: i)", "remove": "X[i] = V\n X = X.removing(i)"}),
    "OrderedDict lists": ("collections.OrderedDict<Int, [T]>", "collections.OrderedDict()", "X[1] = (X[1] ?? []) + [V]", {"grow": "X[1] = (X[1] ?? []) + [V]", "updating": "X = X.updating(1) { v in (v ?? []).appending(V) }"}),
    "OrderedSet": ("collections.OrderedSet<Int>", "collections.OrderedSet()", "X = X.inserting(i)", {"insert": "X = X.inserting(i)", "remove": "X = X.inserting(i).removing(i)"}),
    "PriorityQueue": ("collections.PriorityQueue<Job>", "collections.PriorityQueue()", "X = X.adding(Job(n: i, item: V))", {"add": "X = X.adding(Job(n: i, item: V))", "queue": "X = X.adding(Job(n: i, item: V))\n X = X.removingFirst()"}),
    "DefaultDict": ("collections.DefaultDict<Int, [T]>", "collections.DefaultDict(fallback: [])", "X[1] = (X[1] ?? []) + [V]", {"grow": "X[1] = (X[1] ?? []) + [V]", "entry": "X[i] = [V]", "updating": "X = X.updating(1) { v in v.appending(V) }"}),
}
PLACES = {"class": "self.x", "actor": "self.x", "part": "self.room.x", "mutex": "v"}


def program(kind, change, place, item, size, rounds):
    ty, empty, fill, changes = KINDS[kind]
    inside = lambda text: "\n        ".join(line.strip() for line in text.replace("X", PLACES[place]).split("\n"))
    if place == "mutex":
        # Under a lock, the closure returns the update.
        steps = [line.strip() for line in changes[change].split("\n")]
        write = lambda text: "\n        ".join(f"self.x.withLock {{ v in ({s[4:].replace('X', 'v')}, ()) }}" for s in text)
        owner = f"class Owner {{ let x: Mutex<{ty}> = Mutex({empty}) }}\nimpl Owner {{\n    func fill(_ i: Int) {{ {write([fill])} }}\n    func change(_ i: Int) {{\n        {write(steps)}\n    }}\n}}\n"
    else:
        word = "actor" if place == "actor" else "class"
        field = "var room: Room = Room(x: NONE)" if place == "part" else "var x: TY = NONE"
        owner = f"struct Room {{ var x: TY; let n: Int = 1 }}\n{word} Owner {{ {field} }}\nimpl Owner {{\n    func fill(_ i: Int) {{ {inside(fill)} }}\n    func change(_ i: Int) {{\n        {inside(changes[change])}\n    }}\n}}\n".replace("TY", ty).replace("NONE", empty)
    text = HEAD + owner + f"func main() {{\n    let o = Owner()\n    for i in 0..<{size} {{ o.fill(i) }}\n    for i in {size}..<{size + rounds} {{ o.change(i) }}\n    print(ended.read() >= 0)\n}}\n"
    name, value = ITEMS[item]
    return re.sub(r"\bT\b", name, re.sub(r"\bV\b", lambda _: value, text))


def measure(job):
    folder, *case, size, rounds = job
    path = f"{folder}/" + re.sub(r"\W", "_", "_".join(map(str, job[1:]))) + str(abs(hash(tuple(case))))
    open(path + ".finch", "w").write(program(*case, size, rounds))
    build = [a.finchc, "build", path + ".finch", "-o", path, "--no-cache", "--runtime-lib", a.rt] + ([] if a.debug else ["--release"])
    done = subprocess.run(build, capture_output=True, text=True, stdin=subprocess.DEVNULL)
    if done.returncode:
        return done.stderr[:700]
    counts = []
    for _ in range(3):
        run = subprocess.run([*a.counter.split(), path], capture_output=True, text=True, stdin=subprocess.DEVNULL)
        counts.append(int(re.findall(r"\d+", run.stderr.split("\n,")[0])[-1 if "perf" not in a.counter.split() else 0]))
    return min(counts)


cases = [(kind, change, place, item) for kind, (_, _, _, changes) in KINDS.items() for change, step in changes.items()
         for place in PLACES for item in ITEMS
         if not (kind == "OrderedSet" and item != "Int") and not (place == "mutex" and any(not s.strip().startswith("X = ") for s in step.split("\n") + [KINDS[kind][2]]))]
with tempfile.TemporaryDirectory() as folder:
    jobs = [(folder, *case, size, rounds) for case in cases for size in SIZES for rounds in (1, 1 + ROUNDS)]
    with ThreadPoolExecutor(5) as pool:
        got = dict(zip([job[1:] for job in jobs], pool.map(measure, jobs)))
bad = 0
for case in cases:
    cells = [got[(*case, size, rounds)] for size in SIZES for rounds in (1, 1 + ROUNDS)]
    wrong = [cell for cell in cells if isinstance(cell, str)]
    if wrong:
        bad += 1
        print(case, "ERROR", wrong[0])
        continue
    small, large = (cells[1] - cells[0]) / ROUNDS, (cells[3] - cells[2]) / ROUNDS
    copies = large > 1.25 * small and large > 6000
    bad += copies
    if copies:
        print(f"{' / '.join(case):50} {small / 1000:8.1f} -> {large / 1000:8.1f} thousand COPY")
print(f"{len(cases) - bad} of {len(cases)} cost the same at both sizes")
sys.exit(bool(bad))
