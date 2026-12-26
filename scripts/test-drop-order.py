"""Check that lending arguments never moves the end of an object.

Each program is random but valid. It makes objects with a `drop` method and
objects that a weak reference watches, and passes them through functions,
closures, trait objects, fields, early exits and tasks. After every step it
prints which objects have ended and in which order. In interpreter mode
`finchc interpret --compare` compares `Borrow::Off` against `Borrow::All`;
in `--native` mode debug and release builds are compared.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import random
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]

HEAD = """\
let ended = Atomic(0)
let order = Atomic(0)

class Ticket { let id: Int }
impl Drop for Ticket {
    func drop() {
        _ = ended.add(1)
        _ = order.add((order.read() * 31 + self.id) % 1_000_003 - order.read())
    }
}
class Node { let id: Int }
class Plain { let id: Int; let name: String }
class Box { let ticket: Ticket; let node: Node }
class Cell { var ticket: Ticket; var node: Node }
struct Pair { let ticket: Ticket; let node: Node }
struct Text { let ticket: Ticket; let name: String }

class Watch {
    weak var a: Node?
    weak var b: Node?
    weak var c: Node?
}
impl Watch {
    func node(_ id: Int) -> Node {
        let made = Node(id: id)
        self.c = self.b
        self.b = self.a
        self.a = .some(made)
        return made
    }
    func step(_ name: String) {
        let alive = (self.a?.id ?? 0, self.b?.id ?? 0, self.c?.id ?? 0)
        print(f"{name}: {ended.read()} {order.read()} alive {alive.0} {alive.1} {alive.2}")
    }
}

trait Desk {
    func take(_ w: Watch, _ t: Ticket, _ n: Node) -> Int
    func hold(_ w: Watch, _ p: Pair) -> Ticket
}

func both(_ t: Ticket, _ n: Node) -> (Ticket, Node)? { .some((t, n)) }
func through<T>(_ value: T) -> T { value }
func forget<T>(_ value: T) {}
func look<T>(_ w: Watch, _ value: T, _ read: (T) -> Int) -> Int {
    let got = read(value)
    w.step("looked")
    return got
}
func maker(_ ticket: Ticket, _ node: Node) -> () -> Int { { () in ticket.id + node.id } }
func adder(_ ticket: Ticket) -> (Node) -> Int { { (node: Node) in ticket.id + node.id } }
"""

# Native programs only. The interpreter has no clock.
TASKS = """
import tasks
import time
let waiting = Atomic(0)
func slow(_ ticket: Ticket) -> Int {
    _ = waiting.add(1)
    tasks.sleep(time.Duration.minutes(1))
    return ticket.id
}
func slowly(_ ticket: Ticket, _ text: Text) -> Int { slow(ticket) + text.ticket.id }
"""

# How to read a number from each type, which touches the object.
READ = {
    "Int": "{}",
    "Ticket": "{}.id",
    "Node": "{}.id",
    "Plain": "{}.id",
    "Box": "({0}.ticket.id + {0}.node.id)",
    "Cell": "({0}.ticket.id + {0}.node.id)",
    "Pair": "({0}.ticket.id - {0}.node.id)",
    "Text": "({0}.ticket.id + {0}.name.utf8.count)",
    "Ticket?": "({}?.id ?? 0)",
    "Node?": "({}?.id ?? 0)",
    "[Ticket]": "{}.count",
}
# Fields that an expression can read: owner, field and type of the field.
FIELDS = [
    (owner, field, kind)
    for owner, fields in {
        "Box": {"ticket": "Ticket", "node": "Node"},
        "Cell": {"ticket": "Ticket", "node": "Node"},
        "Pair": {"ticket": "Ticket", "node": "Node"},
        "Text": {"ticket": "Ticket"},
    }.items()
    for field, kind in fields.items()
]
KINDS = [kind for kind in READ if kind != "Int"]


class Program:
    def __init__(self, seed, tasks):
        self.rng = random.Random(seed)
        self.tasks = tasks
        self.functions = []  # name, parameter types, result, can it fail
        self.next = 0

    def fresh(self, prefix):
        self.next += 1
        return f"{prefix}{self.next}"

    def new(self, kind, scope, depth):
        """An expression that makes a new value."""
        self.next += 1
        number = self.next
        part = lambda kind: self.value(kind, scope, depth - 1)
        match kind:
            case "Int":
                return str(number)
            case "Ticket":
                return f"Ticket(id: {number})"
            case "Node":
                return f"w.node({number})"
            case "Plain":
                return f'Plain(id: {number}, name: "plain".repeating(2))'
            case "Box" | "Cell" | "Pair":
                return f"{kind}(ticket: {part('Ticket')}, node: {part('Node')})"
            case "Text":
                return f'Text(ticket: {part("Ticket")}, name: "text".repeating(2))'
            case "Ticket?" | "Node?":
                return f"Optional<{kind[:-1]}>.some({part(kind[:-1])})"
            case "[Ticket]":
                return f"[{part('Ticket')}, {part('Ticket')}]"

    def value(self, kind, scope, depth=2):
        """An expression of this type, often with a temporary object in it."""
        rng, choices = self.rng, []
        names = [name for name, has, _ in scope if has == kind]
        if names:
            choices += [lambda: rng.choice(names)] * 4
        if depth > 0:
            fields = [f for f in FIELDS if f[2] == kind]
            if fields:
                owner, field, _ = rng.choice(fields)
                owners = [name for name, has, _ in scope if has == owner]
                if owners:
                    choices += [lambda: f"{rng.choice(owners)}.{field}"] * 2
            calls = [f for f in self.functions if f[2] == kind and not f[3]]
            if calls:
                choices += [lambda: self.call(rng.choice(calls), scope, depth - 1)] * 3
            choices.append(lambda: f"through({self.value(kind, scope, depth - 1)})")
            if kind == "Ticket":
                choices.append(lambda: f"desk({rng.randrange(2)}).hold(w, {self.value('Pair', scope, depth - 1)})")
            if kind == "Int":
                choices.append(
                    lambda: f"desk({rng.randrange(2)}).take(w, {self.value('Ticket', scope, depth - 1)}, "
                    f"{self.value('Node', scope, depth - 1)})"
                )
                choices.append(lambda: self.read(rng.choice(KINDS), scope, depth))
        if depth <= 0 and choices:
            return rng.choice(choices)()
        if kind == "Int" and choices and rng.random() < 0.9:
            return rng.choice(choices)()
        return rng.choice(choices + [lambda: self.new(kind, scope, depth)] * 3)()

    def read(self, kind, scope, depth=1):
        names = [name for name, has, _ in scope if has == kind]
        if names:
            return READ[kind].format(self.rng.choice(names))
        return "0"

    def call(self, function, scope, depth):
        name, params, _, _ = function
        args = "".join(f", {self.value(kind, scope, depth)}" for kind in params)
        return f"{name}(w{args})"

    def leave(self, result, scope, fails):
        """End the function here."""
        if fails and self.rng.random() < 0.4:
            return f"return .err({self.next})"
        value = self.value(result, scope, 1)
        return f"return .ok({value})" if fails else f"return {value}"

    def block(self, scope, depth, result, fails, looped=False):
        rng, lines, scope = self.rng, [], list(scope)
        for _ in range(rng.randrange(1, 5)):
            lines += self.statement(scope, depth, result, fails, looped)
            if rng.random() < 0.6:
                lines.append(f'w.step("{self.fresh("s")}")')
        return lines

    def statement(self, scope, depth, result, fails, looped):
        rng = self.rng
        kinds = ["maker", "maker", "look", "look", "forget", "map"]
        kinds += ["let"] * 4 + ["var"] * 2 + ["assign"] * 3 + ["read"] * 3 + ["discard"] * 2 + ["closure"] * 2
        if depth > 0:
            kinds += ["if", "if", "loop", "iflet", "scoped", "leave", "optional map", "capture"]
            if self.tasks:
                kinds += ["spawn", "spawn", "par let", "par let", "cancelled"]
            if fails:
                kinds += ["try"] * 3
        match rng.choice(kinds):
            case "let" | "var" as word:
                kind = rng.choice(KINDS)
                value, name = self.value(kind, scope), self.fresh("v")
                scope.append((name, kind, word == "var"))
                return [f"{word} {name}: {kind} = {value}"]
            case "assign":
                targets = [(name, kind) for name, kind, mutable in scope if mutable]
                for name, kind, _ in scope:
                    if kind == "Cell":
                        targets += [(f"{name}.ticket", "Ticket"), (f"{name}.node", "Node")]
                if targets:
                    name, kind = rng.choice(targets)
                    return [f"{name} = {self.value(kind, scope)}"]
            case "read":
                return [f'print(f"value {{{self.value("Int", scope)}}}")']
            case "discard":
                return [f"_ = {self.value(rng.choice(KINDS), scope)}"]
            case "forget":
                return [f"forget({self.value(rng.choice(KINDS), scope)})"]
            case "maker":
                name, step = self.fresh("f"), f'w.step("{self.fresh("s")}")'
                ticket, node = self.value("Ticket", scope), self.value("Node", scope)
                again = self.value("Node", scope)
                return rng.choice([
                    [f"let {name} = maker({ticket}, {node})", step, f"_ = {name}()"],
                    [f"_ = maker({ticket}, {node})()"],
                    [f"let {name} = adder({ticket})", f"_ = {name}({node})", step, f"_ = {name}({again})"],
                    [f"_ = adder({ticket})({node})"],
                ])
            case "look":
                kind, p = rng.choice(KINDS), self.fresh("p")
                inner = [(p, kind, False)]
                body = [*self.block(inner, 0, None, False), f"return {READ[kind].format(p)}"]
                value = self.value(kind, scope)
                return [f"_ = look(w, {value}) {{ ({p}: {kind}) -> Int in", *body, "}"]
            case "map":
                p, got = self.fresh("p"), self.fresh("v")
                value = self.value("Ticket", [(p, "Ticket", False)], 1)
                items = self.value("[Ticket]", scope)
                scope.append((got, "[Ticket]", False))
                return [f"let {got} = {items}.map {{ ({p}: Ticket) -> Ticket in", f"_ = {p}.id", f"return {value}", "}"]
            case "cancelled":
                held = [i for i in scope if not i[2] and i[1] in ("Ticket", "Text")]
                call = f"slowly({self.shared('Ticket', held)}, {self.shared('Text', held)})"
                # Cancel it once it waits, so that every run does the same.
                stop, got = self.fresh("c"), self.fresh("v")
                return [
                    f"let {stop} = tasks.Cancellation()",
                    "withScope { scope in",
                    "scope.spawn {",
                    f"let {got}: Result<Int, tasks.CancellationError<Never>> = tasks.withCancellation({stop}) {{ .ok({call}) }}",
                    f"precondition({got}.isErr)",
                    "}",
                    "while waiting.read() == 0 { tasks.sleep(time.Duration.milliseconds(1)) }",
                    f"{stop}.cancel()",
                    "}",
                    "_ = waiting.add(-1)",
                    f'w.step("{self.fresh("s")}")',
                ]
            case "closure":
                # The parameters shadow nothing. The body forwards, keeps or
                # only reads them. Then the closure is called with temporaries.
                params = [rng.choice(KINDS) for _ in range(rng.randrange(1, 4))]
                inner = [(self.fresh("p"), kind, False) for kind in params]
                out = rng.choice(["Int", "Int", *KINDS])
                body = self.block(inner, 0, None, False)
                body.append(f"return {self.value(out, inner, 1)}")
                name, got = self.fresh("f"), self.fresh("v")
                head = ", ".join(f"{p}: {kind}" for p, kind, _ in inner)
                lines = [f"let {name} = {{ ({head}) -> {out} in", *body, "}"]
                args = lambda: ", ".join(self.value(kind, scope) for kind in params)
                lines.append(f"let {got} = {name}({args()})")
                lines.append(f'w.step("{self.fresh("s")}")')
                scope.append((got, out, False))
                if rng.random() < 0.4:
                    lines.append(f"_ = {name}({args()})")
                return lines
            case "capture":
                name = self.fresh("f")
                held = [item for item in scope if not item[2]]
                return [
                    f"let {name} = {{ () -> Int in",
                    *self.block(held, 0, None, False),
                    f"return {self.value('Int', held, 1)}",
                    "}",
                    f"_ = {name}()",
                ]
            case "if":
                lines = [f"if {self.value('Int', scope)} % 2 == {rng.randrange(2)} {{"]
                lines += self.block(scope, depth - 1, result, fails, looped)
                if rng.random() < 0.5:
                    lines += ["} else {", *self.block(scope, depth - 1, result, fails, looped)]
                return [*lines, "}"]
            case "loop":
                turn = self.fresh("i")
                inside = [*scope, (turn, "Int", False)]
                body = self.block(inside, depth - 1, result, fails, True)
                return [f"for {turn} in 0..<2 {{", *body, f'if {turn} > 5 {{ print("") }}', "}"]
            case "iflet" if rng.random() < 0.3:
                parts = [(rng.choice([self.fresh("v"), "_"]), kind, False) for kind in ("Ticket", "Node")]
                names = ", ".join(name for name, _, _ in parts)
                value = f"both({self.value('Ticket', scope, 1)}, {self.value('Node', scope, 1)})"
                inside = [*scope, *(part for part in parts if part[0] != "_")]
                return [f"if let ({names}) = {value} {{", *self.block(inside, depth - 1, result, fails, looped), "}"]
            case "iflet":
                kind, name = rng.choice(["Ticket", "Node"]), self.fresh("v")
                value = self.value(kind + "?", scope)
                inside = [*scope, (name, kind, False)]
                return [f"if let {name} = {value} {{", *self.block(inside, depth - 1, result, fails, looped), "}"]
            case "optional map":
                names = [name for name, kind, _ in scope if kind == "Ticket?"]
                if names:
                    p, got = self.fresh("p"), self.fresh("v")
                    scope.append((got, "Ticket?", False))
                    value = self.value("Ticket", [(p, "Ticket", False)], 1)
                    keep = f"_ = {p}.id"
                    return [f"let {got}: Ticket? = {rng.choice(names)}.map {{ {p} in", keep, f"return {value}", "}"]
            case "scoped":
                held = [item for item in scope if not item[2]]
                body = self.block(held, 0, None, False)
                return ["scoped {", *body, "} onExit: {", "_ = ended.read()", "}"]
            case "leave":
                condition = f"{self.value('Int', scope)} % 3 == 0"
                exits = [self.leave(result, scope, fails)]
                if looped:
                    exits += ["break", "continue"]
                return [f"if {condition} {{ {rng.choice(exits)} }}"]
            case "try":
                calls = [f for f in self.functions if f[3]]
                if calls:
                    function, name = rng.choice(calls), self.fresh("v")
                    call = self.call(function, scope, 1)
                    scope.append((name, function[2], False))
                    return [f"let {name} = {call}?"]
            case "spawn" | "par let" as form:
                # Only what several tasks may use goes in, and the parent waits.
                ok = ("Ticket", "Plain", "Text", "Ticket?", "[Ticket]", "Int")
                held = [i for i in scope if not i[2] and i[1] in ok]
                kind = rng.choice(["Ticket", "Text", "[Ticket]", "Ticket?"])
                name, value = self.fresh("v"), self.shared(kind, held)
                if form == "par let":
                    scope.append((name, kind, False))
                    return [f"par let {name} = same{ok.index(kind)}({value})", f"_ = {READ[kind].format(name)}"]
                moved = []
                if rng.random() < 0.4:
                    moved, value = [f"let {name}: {kind} = {value}"], f"move {name}"
                return [*moved, "withScope { scope in", f"scope.spawn {{ _ = same{ok.index(kind)}({value}) }}", "}"]
        return []

    def shared(self, kind, scope):
        """A value that a task can use, without the watch."""
        names = [name for name, has, _ in scope if has == kind]
        if names and self.rng.random() < 0.6:
            return self.rng.choice(names)
        self.next += 1
        ticket = f"Ticket(id: {self.next})"
        return {
            "Ticket": ticket,
            "Text": f'Text(ticket: {ticket}, name: "t".repeating(3))',
            "Ticket?": f"Optional<Ticket>.some({ticket})",
            "[Ticket]": f"[{ticket}]",
        }[kind]

    def function(self, head, params, result, fails=False):
        scope = [(self.fresh("p"), kind, False) for kind in params]
        listed = "".join(f", _ {name}: {kind}" for name, kind, _ in scope)
        returns = f"Result<{result}, Int>" if fails else result
        body = self.block(scope, 2, result, fails)
        value = self.value(result, scope, 1)
        body.append(f"return .ok({value})" if fails else f"return {value}")
        return [f"func {head}(_ w: Watch{listed}) -> {returns} {{", *body, "}"]

    def source(self):
        rng, lines = self.rng, []
        for index, kind in enumerate(("Ticket", "Plain", "Text", "Ticket?", "[Ticket]", "Int")):
            lines.append(f"func same{index}(_ v: {kind}) -> {kind} {{ v }}")
        for desk in "AB":
            lines += [f"struct Desk{desk} {{ let id: Int }}", f"impl Desk for Desk{desk} {{"]
            # Methods call no trait method, so that no program runs forever.
            self.functions, kept = [], self.functions
            value, self.value = self.value, self.simple
            lines += self.function("take", ["Ticket", "Node"], "Int")
            lines += self.function("hold", ["Pair"], "Ticket")
            self.value, self.functions = value, kept
            lines.append("}")
        lines.append("func desk(_ n: Int) -> any Desk { if n == 0 { return DeskA(id: 1) } else { return DeskB(id: 2) } }")
        for _ in range(rng.randrange(3, 7)):
            params = [rng.choice(KINDS) for _ in range(rng.randrange(0, 4))]
            result, fails, name = rng.choice(["Int", *KINDS]), rng.random() < 0.3, self.fresh("g")
            lines += self.function(name, params, result, fails)
            self.functions.append((name, params, result, fails))
        lines += ["func main() {", "let w = Watch(a: nil, b: nil, c: nil)"]
        for function in self.functions:
            for _ in range(2):
                lines += [f"_ = {self.call(function, [], 2)}", f'w.step("{self.fresh("main")}")']
        return (TASKS + HEAD if self.tasks else HEAD) + "\n".join([*lines, "}"]) + "\n"

    def simple(self, kind, scope, depth=1):
        names = [name for name, has, _ in scope if has == kind]
        if names and self.rng.random() < 0.7:
            return self.rng.choice(names)
        if kind == "Int":
            return self.read(self.rng.choice(KINDS), scope)
        return self.new(kind, scope, depth)


def run(command, timeout=120):
    env = dict(os.environ, NO_COLOR="1")
    done = subprocess.run(command, env=env, capture_output=True, text=True, timeout=timeout)
    return done.returncode, done.stdout, done.stderr


def check(options, folder, seed):
    """Nothing if all profiles agree, or what went wrong."""
    source = folder / f"{seed}.finch"
    source.write_text(Program(seed, options.native).source(), encoding="utf-8")
    if options.native:
        profiles = ("debug",) if options.debug else ("debug", "release")
        seen, lines = {}, 0
        for profile in profiles:
            binary = folder / f"{seed}-{profile}"
            build = [options.compiler, "build", source, "--no-cache", "-o", binary]
            build += ["--runtime-lib", options.runtime_lib]
            if profile == "release":
                build.append("--release")
            code, out, err = run(build)
            if code == 0:
                code, out, err = run([binary])
                binary.unlink()
            if code != 0:
                kind = "invalid" if profile == "debug" and "error[E" in err else "failed"
                return kind, f"{profile}: {err[:500] or out[-300:]}", 0
            seen[profile], lines = out, len(out.splitlines())
        if len(seen) > 1 and seen["release"] != seen["debug"]:
            pairs = zip(seen["debug"].splitlines(), seen["release"].splitlines())
            first = next((f"{a!r} became {b!r}" for a, b in pairs if a != b), "the length")
            return "different", f"release: {first}", 0
    else:
        code, out, err = run([options.compiler, "interpret", source, "--compare", "--release"])
        if code != 0:
            if "MIR executions disagree" in err:
                return "different", err[:500], 0
            kind = "invalid" if "error[E" in err else "failed"
            return kind, err[:500] or out[-300:], 0
        lines = len(out.splitlines())
    source.unlink()
    return "same", "", lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--native", action="store_true", help="build programs, and use tasks in them")
    parser.add_argument("--debug", action="store_true", help="native programs without --release")
    parser.add_argument("--count", type=int, default=300)
    parser.add_argument("--first", type=int, default=0, help="seed of the first program")
    parser.add_argument("--workers", type=int, default=min(4, os.cpu_count() or 1))
    parser.add_argument("--keep", type=Path, help="folder for the programs that differ")
    options = parser.parse_args()
    options.compiler = options.compiler.resolve(strict=True)
    options.runtime_lib = options.runtime_lib or options.compiler.with_name("libfinch_rt.a")
    with tempfile.TemporaryDirectory() as work:
        folder = options.keep or Path(work)
        folder.mkdir(parents=True, exist_ok=True)
        seeds = range(options.first, options.first + options.count)
        with ThreadPoolExecutor(options.workers) as pool:
            results = list(pool.map(lambda seed: check(options, folder, seed), seeds))
    # A few native programs break a rule about tasks. The compiler refuses them.
    refused = sum(result[0] == "invalid" for result in results)
    many = refused * 5 > len(results)
    fine = ("same",) if many else ("same", "invalid")
    bad = [(seed, *result) for seed, result in zip(seeds, results) if result[0] not in fine]
    for seed, kind, why in [(seed, kind, why) for seed, kind, why, _ in bad][:10]:
        print(f"seed {seed} {kind}: {why}")
    lines = sum(result[2] for result in results)
    same = sum(result[0] == "same" for result in results)
    print(f"{same} of {len(results) - refused} programs agree, {refused} refused, {lines} lines compared")
    return bool(bad) or not lines


if __name__ == "__main__":
    sys.exit(main())
