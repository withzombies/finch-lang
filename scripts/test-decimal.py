#!/usr/bin/env python3
"""Compare `Decimal` and `money` with Python's `decimal` on random cases.

Python's module is an implementation that Finch does not share code with.
The script writes the cases, builds a Finch program that answers them, and
compares every answer as text, so a missing or extra zero is a failure too.
Powers are calculated exactly in Python and rounded once, as Finch does.

    python3 -I scripts/test-decimal.py            # 200,000 cases
    python3 -I scripts/test-decimal.py --cases 5000 --seed 7

It needs target/release/finchc and its runtime, see AGENTS.md.
"""

import argparse
import decimal
import random
import subprocess
import sys
import tempfile
from collections import Counter
from decimal import Decimal
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LIMIT = 10**28  # A `Decimal` has at most 28 digits.
MODES = {
    "halfEven": decimal.ROUND_HALF_EVEN,
    "halfUp": decimal.ROUND_HALF_UP,
    "down": decimal.ROUND_DOWN,
    "floor": decimal.ROUND_FLOOR,
    "ceiling": decimal.ROUND_CEILING,
}
CURRENCIES = {"JPY": 0, "EUR": 2, "KWD": 3, "CLF": 4}

CLIENT = r"""
import bignum
import decimal
import fs
import money
import strings

func dec(_ text: String) -> Decimal {
    Decimal.parse(text).unwrapOr(Decimal(-777))
}

func int(_ text: String) -> Int {
    strings.parseInt(text).unwrapOr(-777)
}

func show(_ value: Decimal?) -> String {
    if let value { return f"{value}" }
    return "nil"
}

func mode(_ name: String) -> bignum.RoundingMode {
    match name {
        case "halfEven" => .halfEven
        case "halfUp" => .halfUp
        case "down" => .down
        case "floor" => .floor
        case _ => .ceiling
    }
}

func order(_ a: Decimal, _ b: Decimal) -> String {
    // The operators and the hash must say the same as `compare`.
    let same = Set.from([a, b]).count == 1
    return match a.compare(to: b) {
        case .less => if a < b && !(a == b) && !same { "less" } else { "broken" }
        case .greater => if a > b && a != b && !same { "greater" } else { "broken" }
        case .equal => if a == b && a <= b && same { "equal" } else { "broken" }
    }
}

func shares(_ amount: money.Money, _ ratios: String) -> String {
    let parts = amount.allocate(ratios.split(separator: ",").map { text in int(text) })
    var sum = money.Money(Decimal(0), amount.currency)
    for part in parts { sum += part }
    if sum != amount { return "the shares do not add up" }
    return parts.map { part in f"{part.amount}" }.join(",")
}

func whole(_ value: Decimal, _ rounding: bignum.RoundingMode) -> String {
    if let units = value.toInt(rounding: rounding) { return f"{units}" }
    return "nil"
}

func units(_ amount: money.Money) -> String {
    match amount.minorUnits() {
        case let .ok(count) => f"{count} {money.Money.of(minor: count, amount.currency) == amount}"
        case .err(.tooPrecise(_)) => "tooPrecise"
        case .err(_) => "tooLarge"
    }
}

func aboutMoney(_ p: [String]) -> String {
    let currency = money.Currency.of(p[2]).unwrapOr(money.Currency.eur)
    let amount = money.Money(dec(p[1]), currency)
    return match p[0] {
        case "mround" => f"{amount.rounded(mode(p[3]))}"
        case "alloc" => shares(amount, p[3])
        case "minor" => units(amount)
        case _ => "unknown case"
    }
}

func answer(_ p: [String]) -> String {
    let a = dec(p[1])
    return match p[0] {
        case "add" => show(a.checkedAdd(dec(p[2])))
        case "sub" => show(a.checkedSubtract(dec(p[2])))
        case "mul" => show(a.checkedMultiply(dec(p[2])))
        case "cmp" => order(a, dec(p[2]))
        case "round" => show(.some(a.round(scale: int(p[2]), mode: mode(p[3]))))
        case "div" => show(a.checkedDiv(by: dec(p[2]), scale: int(p[3]), rounding: mode(p[4])))
        case "int" => whole(a, mode(p[2]))
        case "norm" => f"{a.normalized()} {(-a).abs() == a.abs()}"
        case "pow" => show(a.checkedPow(int(p[2]), scale: int(p[3]), rounding: mode(p[4])))
        case _ => aboutMoney(p)
    }
}

func main() -> Result<Void, FsError> {
    let text = fs.readString("cases.txt")?
    var lines: [String] = []
    for line in text.split(separator: "\n") {
        if line.isEmpty { continue }
        lines = lines.appending(answer(line.split(separator: " ")))
        if lines.count == 2000 {
            print(lines.join("\n"))
            lines = []
        }
    }
    if !lines.isEmpty { print(lines.join("\n")) }
    return .ok(())
}
"""


def text(digits, scale, negative):
    """The text of `digits / 10^scale`. Zero has no sign."""
    padded = str(digits).rjust(scale + 1, "0")
    plain = padded[:-scale] + "." + padded[-scale:] if scale else padded
    return ("-" if negative and digits else "") + plain


def parts(value):
    _, digits, exponent = value.as_tuple()
    number = int("".join(map(str, digits)))
    if exponent > 0:
        return number * 10**exponent, 0
    return number, -exponent


def fitted(value):
    """An exact result. Zeros at the end go, one at a time, until it fits."""
    number, scale = parts(value)
    while (number >= LIMIT or scale > 28) and scale > 0 and number % 10 == 0:
        number //= 10
        scale -= 1
    if number >= LIMIT or scale > 28:
        return "nil"
    return text(number, scale, value < 0)


def at_scale(value):
    """A result at the scale that was asked for, or nothing."""
    number, scale = parts(value)
    return "nil" if number >= LIMIT else text(number, scale, value < 0)


def some_decimal(rng, most=28):
    count = rng.choice([1, 2, 4, 9, 10, 11, 18, 19, 20, 27, 28]) if rng.random() < 0.8 else rng.randint(1, 28)
    count = min(count, most)
    number = rng.randrange(10**count) if rng.random() < 0.9 else 10**count - 1 - rng.randrange(3)
    if rng.random() < 0.15:
        number -= number % 10 ** rng.randint(1, count)
    scale = rng.choice([0, 0, 2, 2, 2, 4, 9, 28, rng.randint(0, 28)])
    return text(number, scale, rng.random() < 0.3)


def shares(units, ratios):
    """Whole units by ratio, rounded down. The first shares with a ratio get what is left."""
    size, total = abs(units), sum(ratios)
    given = [size * ratio // total for ratio in ratios]
    left = size - sum(given)
    for at, ratio in enumerate(ratios):
        if ratio > 0 and left > 0:
            given[at] += 1
            left -= 1
    return [-share if units < 0 else share for share in given]


def one_case(rng):
    a, b = some_decimal(rng), some_decimal(rng)
    x, y = Decimal(a), Decimal(b)
    kind = rng.choice(["add", "sub", "mul", "cmp", "same", "round", "div", "int", "norm", "pow", "mround", "alloc", "minor"])
    scale, mode = rng.choice([0, 2, 2, 4, 10, 28]), rng.choice(list(MODES))
    unit = Decimal(1).scaleb(-scale)
    if kind == "add":
        return f"add {a} {b}", fitted(x + y)
    if kind == "sub":
        return f"sub {a} {b}", fitted(x - y)
    if kind == "mul":
        return f"mul {a} {b}", fitted(x * y)
    if kind == "same":
        # The same value with more zeros, where they fit.
        number, places = parts(x)
        more = rng.randint(0, 3)
        if places + more <= 28 and number * 10**more < LIMIT:
            b = text(number * 10**more, places + more, x < 0)
            y = Decimal(b)
    if kind in ("cmp", "same"):
        return f"cmp {a} {b}", "less" if x < y else "greater" if x > y else "equal"
    if kind == "round" and scale <= parts(x)[1]:
        return f"round {a} {scale} {mode}", at_scale(x.quantize(unit, rounding=MODES[mode]))
    if kind in ("round", "div"):
        if y == 0:
            return f"div {a} {b} {scale} {mode}", "nil"
        return f"div {a} {b} {scale} {mode}", at_scale((x / y).quantize(unit, rounding=MODES[mode]))
    if kind == "int":
        whole = int(x.quantize(Decimal(1), rounding=MODES[mode]))
        return f"int {a} {mode}", str(whole) if -(2**63) <= whole < 2**63 else "nil"
    if kind == "norm":
        number, places = parts(x)
        while places > 0 and number % 10 == 0:
            number //= 10
            places -= 1
        return f"norm {a}", text(number, places, x < 0) + " true"
    if kind == "pow":
        # Mostly numbers near one, as for interest, and now and then a long one.
        if rng.random() < 0.6:
            a = text(10**9 + rng.randrange(-(10**7), 10**8), 9, False)
        exponent = rng.choice([0, 1, 2, 3, 12, 12, 24, 60, 360, rng.randint(0, 40), rng.randint(0, 2000)])
        with decimal.localcontext() as exact:
            # Room for the exact power and for 28 more places when it is rounded.
            exact.prec = 30 * max(exponent, 1) + 100
            exact.Emax = decimal.MAX_EMAX
            power = Decimal(a) ** exponent if exponent else Decimal(1)
            rounded = power.quantize(unit, rounding=MODES[mode]) if power.adjusted() < 60 else None
        return f"pow {a} {exponent} {scale} {mode}", "nil" if rounded is None else at_scale(rounded)
    code = rng.choice(list(CURRENCIES))
    digits = CURRENCIES[code]
    if kind == "mround":
        a = some_decimal(rng, most=20)
        rounded = Decimal(a).quantize(Decimal(1).scaleb(-digits), rounding=MODES[mode])
        return f"mround {a} {code} {mode}", f"{at_scale(rounded)} {code}"
    if kind == "minor":
        a = some_decimal(rng, most=rng.choice([6, 12, 21]))
        number, places = parts(Decimal(a))
        while places > 0 and number % 10 == 0:
            number //= 10
            places -= 1
        if places > digits:
            return f"minor {a} {code}", "tooPrecise"
        units = number * 10 ** (digits - places) * (-1 if Decimal(a) < 0 else 1)
        if number * 10 ** (digits - places) >= LIMIT or not -(2**63) <= units < 2**63:
            return f"minor {a} {code}", "tooLarge"
        return f"minor {a} {code}", f"{units} true"
    units = rng.choice([rng.randrange(-500, 2000), rng.randrange(10**12), -rng.randrange(10**15)])
    ratios = [rng.choice([0, 1, 1, 2, 3, 7, 33, 50, rng.randrange(1, 10**6)]) for _ in range(rng.randint(1, 8))]
    if sum(ratios) == 0:
        ratios[0] = 1
    amount = text(abs(units), digits, units < 0)
    answer = ",".join(text(abs(share), digits, share < 0) for share in shares(units, ratios))
    return f"alloc {amount} {code} {','.join(map(str, ratios))}", answer


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--cases", type=int, default=200_000)
    parser.add_argument("--seed", type=int, default=20261225)
    parser.add_argument("--finchc", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path, default=ROOT / "target/release/libfinch_rt.a")
    args = parser.parse_args()
    decimal.getcontext().prec = 200
    rng = random.Random(args.seed)
    cases = [one_case(rng) for _ in range(args.cases)]
    with tempfile.TemporaryDirectory() as scratch:
        scratch = Path(scratch)
        (scratch / "main.finch").write_text(CLIENT)
        (scratch / "cases.txt").write_text("".join(case + "\n" for case, _ in cases))
        build = [args.finchc, "build", "main.finch", "-o", "client", "--release", "--no-cache",
                 "--runtime-lib", args.runtime_lib]
        subprocess.run(build, cwd=scratch, check=True)
        ran = subprocess.run([scratch / "client"], cwd=scratch, capture_output=True, text=True, timeout=600)
    if ran.returncode != 0:
        print(ran.stderr[-2000:], file=sys.stderr)
        return f"the Finch program stopped with {ran.returncode} after {len(ran.stdout.splitlines())} answers"
    answers = ran.stdout.splitlines()
    if len(answers) != len(cases):
        return f"{len(cases)} cases and {len(answers)} answers"
    counts, wrong = Counter(), []
    for (case, expected), answer in zip(cases, answers):
        counts[case.split()[0]] += 1
        if answer != expected:
            wrong.append((case, expected, answer))
    for case, expected, answer in wrong[:20]:
        print(f"{case}\n  Python: {expected}\n  Finch:  {answer}", file=sys.stderr)
    print(", ".join(f"{count} {kind}" for kind, count in sorted(counts.items())))
    if wrong:
        return f"{len(wrong)} of {len(cases)} answers differ from Python's decimal"
    print(f"all {len(cases)} answers agree with Python's decimal (seed {args.seed})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
