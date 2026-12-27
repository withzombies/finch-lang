"""Cancel tasks while methods change the fields of a shared actor.

Each program is random. Writers change ledgers in the fields of one actor, in
every form of the promise, and are cancelled at random moments. Readers look at
the ledgers all the time. A ledger that is empty, half written or lost shows as
a wrong sum. At the end each token has ended once or is still in a ledger.

    python3 -I cancel.py TOOLS FIRST COUNT [WORKERS]

TOOLS is a folder with `finchc` and `libfinch_rt.a`. Each program is built in
both profiles and runs three times.
"""

import collections
from concurrent.futures import ThreadPoolExecutor
import pathlib
import random
import subprocess
import sys
import tempfile

HEAD = """import collections
import tasks

let made = Atomic(0)
let ended = Atomic(0)
let wrong = Atomic(0)
let going = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = ended.add(1) } }
func token(_ id: Int) -> Token { _ = made.add(1); return Token(id: id) }

// `count` and `sum` always describe `tokens`, and `start` never changes.
struct Ledger { let tokens: [Token] = []; let names: [Int: [Int]] = [:]; let count: Int = 0; let sum: Int = 0; let start: Int = 0 }
func fresh() -> Ledger { Ledger(start: 7).adding(1).adding(2) }
impl Ledger {
    func adding(_ id: Int) -> Ledger {
        let tokens = self.tokens.appending(token(id))
        var names = self.names
        names[id % 3] = (names[id % 3] ?? []) + [id]
        return self.copy(tokens: tokens, names: names, count: self.count + 1, sum: self.sum + id)
    }
    func dropping() -> Ledger {
        if self.count < 3 { return self }
        let id = self.tokens[0].id
        let tokens = self.tokens.removingFirst()
        return self.copy(tokens: tokens, count: self.count - 1, sum: self.sum - id)
    }
    func filling(_ n: Int) -> Ledger {
        var all = self
        for id in 0..<n { all = all.adding(id) }
        for _ in 0..<n { all = all.dropping() }
        return all
    }
    func with(_ change: (Ledger) -> Ledger) -> Ledger { let next = change(self); return next.adding(3) }
    func waiting(_ n: Int) -> Ledger {
        let next = self.adding(n)
        tasks.yieldNow()
        return next.dropping()
    }
    func checked(_ n: Int) -> Result<Ledger, String> {
        let next = self.adding(n)
        return if n % 3 == 0 { .err("no") } else { .ok(next) }
    }
    func isRight() -> Bool {
        var sum = 0
        for token in self.tokens { sum += token.id }
        return self.start == 7 && self.count == self.tokens.count && self.count > 1 && sum == self.sum && self.names.count > 1
    }
}
impl Addable for Ledger { func adding(_ other: Ledger) -> Ledger { let more = self.filling(other.count % 5); return more.adding(1) } }
struct Room { var ledger: Ledger; let tag: Int = 0 }
actor Desk {
    var plain: Ledger = fresh()
    var room: Room = Room(ledger: fresh())
    var rows: [Ledger] = [fresh(), fresh()]
    var map: [Int: Ledger] = [1: fresh()]
    var table: collections.OrderedDict<Int, Ledger> = [1: fresh()]
    var queue: collections.Deque<Ledger> = [fresh()]
    var maybe: Ledger? = .some(fresh())
    var bonus: Int = 0
}
"""
PLACES = {
    "self.plain": "self.plain", "self.room.ledger": "self.room.ledger", "self.rows[1]": "self.rows[1]",
    "self.map[1]": "(self.map[1] ?? fresh())", "self.table[1]": "(self.table[1] ?? fresh())",
    "self.queue[0]": "self.queue[0]",
}


def value(r, read, depth=0):
    call = r.choice([
        ".adding(k)", ".dropping()", ".filling(k * 20)", ".filling(k * 20)", ".filling(200)",
        ".with { all in all.filling(k + 30) }", ".with { all in all.adding(self.bonus) }",
        ".with { all in all.adding(self.plain.count % 9) }", ".waiting(k)",
    ])
    text = read + call
    return value(r, text, depth + 1) if depth < 2 and r.random() < .3 else text


def program(seed):
    r = random.Random(seed)
    methods = []
    for number in range(8):
        lines = []
        for _ in range(r.randrange(1, 4)):
            place = r.choice(list(PLACES))
            read = PLACES[place]
            choice = r.random()
            if choice < .7:
                lines.append(f"{place} = {value(r, read)}")
            elif choice < .8:
                lines.append(f"self.maybe = self.maybe.map {{ all in all.filling(k + {r.randrange(60)}) }}")
            elif choice < .9:
                lines.append(f"{place} = {read} + {r.choice(list(PLACES.values()))}")
            else:
                lines.append(f"if case let .ok(next) = {read}.checked(k) {{ {place} = next }}")
            if r.random() < .3:
                lines.append("self.bonus = (self.bonus + k) % 11")
            if r.random() < .2:
                lines.append("tasks.yieldNow()")
        body = "\n        ".join(lines)
        methods.append(f"    func change{number}(_ k: Int) {{\n        {body}\n    }}\n")
    everything = [*PLACES.values(), "(self.maybe ?? fresh())"]
    checks = "\n        ".join(f"if !{read}.isRight() {{ _ = wrong.add(1) }}" for read in everything)
    live = " + ".join(f"{read}.count" for read in [*PLACES.values(), "self.rows[0]", "(self.maybe ?? fresh())"])
    calls = "\n            ".join(f"desk.change{r.randrange(8)}(k + {r.randrange(5)})" for _ in range(4))
    return f"""{HEAD}impl Desk {{
{''.join(methods)}    func look() {{
        {checks}
    }}
    func live() -> Int {{ {live} }}
}}
func work(_ desk: Desk, _ round: Int) {{
    let stop = tasks.Cancellation()
    withScope {{ scope in
        scope.spawn {{
            for _ in 0..<(round * {r.randrange(3, 40)} % 97) {{ tasks.yieldNow() }}
            stop.cancel()
        }}
        let _: Result<Void, CancellationError<Never>> = tasks.withCancellation(stop) {{
            for k in 0..<30 {{
            {calls}
            }}
            return .ok(())
        }}
    }}
}}
func all() {{
    let desk = Desk()
    withScope {{ scope in
        for writer in 0..<4 {{ scope.spawn {{ for round in 0..<8 {{ work(desk, round * 4 + writer) }} }} }}
        for _ in 0..<2 {{ scope.spawn {{ for _ in 0..<200 {{ desk.look(); tasks.yieldNow() }} }} }}
    }}
    desk.look()
    _ = going.add(desk.live())
}}
func main() {{
    all()
    print(f"{{wrong.read()}} wrong, {{made.read() - ended.read()}} left, {{going.read() > 1}}")
}}
"""


def check(job):
    seed, tools = job
    with tempfile.TemporaryDirectory() as folder:
        source = pathlib.Path(folder, "cancel.finch")
        source.write_text(program(seed))
        for profile in ([], ["--release"]):
            binary = str(source.with_suffix(""))
            build = subprocess.run(
                [f"{tools}/finchc", "build", str(source), "-o", binary, "--no-cache",
                 "--runtime-lib", f"{tools}/libfinch_rt.a", *profile],
                capture_output=True, text=True, stdin=subprocess.DEVNULL,
            )
            if build.returncode:
                return seed, "refused", build.stderr[:900]
            for _ in range(3):
                run = subprocess.run([binary], capture_output=True, text=True, timeout=120, stdin=subprocess.DEVNULL)
                if run.returncode or run.stdout != "0 wrong, 0 left, true\n":
                    return seed, "WRONG", f"{profile} {run.returncode} {run.stdout}{run.stderr[:600]}"
    return seed, "right", ""


def main():
    tools, first, count = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    workers = int(sys.argv[4]) if len(sys.argv) > 4 else 4
    totals = collections.Counter()
    with ThreadPoolExecutor(workers) as pool:
        for seed, state, detail in pool.map(check, ((s, tools) for s in range(first, first + count))):
            totals[state] += 1
            if detail and totals[state] < 4:
                print(f"seed {seed}: {state}\n{detail}")
    print(dict(totals))
    return totals["right"] != count


if __name__ == "__main__":
    sys.exit(main())
