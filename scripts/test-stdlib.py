"""Compare native Finch with independent, deterministic, offline reference results."""

import argparse
import base64
from collections import Counter
import csv
from datetime import date, timedelta
import decimal
import gzip
from io import BytesIO, StringIO
import ipaddress
import itertools
import json
import math
from pathlib import Path
import posixpath
import random
import re
import shlex
import struct
import subprocess
import sys
import tempfile
from urllib.parse import quote_from_bytes, urljoin
import zlib

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "stress/stdlib/check.finch"
MIN, MAX = -(1 << 63), (1 << 63) - 1
EPOCH = date(1970, 1, 1)


def fields(*values):
    return " ".join(str(v).lower() if isinstance(v, bool) else str(v) for v in values)


def dates(rng, samples):
    # Week 1 can start in December. January 1 can belong to week 52 or 53.
    days = {date.min, date.max}
    for year in (4, 100, 400, 1582, 1600, 1700, 1800, 1900, 1969, 1970, 2000, 2038, 2100, 2400):
        for month in (1, 3):
            for offset in range(-7, 8):
                days.add(date(year, month, 1) + timedelta(days=offset))
    for _ in range(samples):
        days.add(date.fromordinal(rng.randint(1, date.max.toordinal())))
    for day in sorted(days):
        epoch_days = (day - EPOCH).days
        ordinal = (day - date(day.year, 1, 1)).days + 1
        yield f"date,{epoch_days}", fields(day.isoformat(), epoch_days, ordinal, *day.isocalendar())


def addresses(rng, samples):
    for kind, bits, fixed in [
        (ipaddress.IPv4Address, 32, ["0.0.0.0", "127.255.1.2", "224.0.0.1", "255.255.255.255"]),
        (ipaddress.IPv6Address, 128, ["::", "::1", "ff02::1", "2001:db8:aa:bb::cc", "ffff::ffff"]),
    ]:
        # Exercise both sides of every octet and machine-word boundary.
        pairs = [(kind(literal), n) for literal in fixed for n in range(bits + 1)]
        pairs.extend((kind(rng.getrandbits(bits)), rng.randint(0, bits)) for _ in range(samples))
        for addr, n in pairs:
            network = ipaddress.ip_network((addr, n), strict=False).network_address
            yield f"ip,{addr},{n}", fields(
                addr.packed.hex(), network.packed.hex(), n,
                addr.is_loopback, addr.is_multicast, addr.is_unspecified
            )


def arithmetic(rng, samples):
    edges = (MIN, MIN + 1, -(1 << 32), -3, -2, -1, 0, 1, 2, 3, 1 << 32, MAX - 1, MAX)
    pairs = itertools.chain(
        itertools.product(edges, repeat=2),
        ((rng.randint(MIN, MAX), rng.randint(MIN, MAX)) for _ in range(samples)),
    )
    for a, b in pairs:
        # Python integers do not overflow. Clamp only the mathematical result.
        saturated = [max(MIN, min(n, MAX)) for n in (a + b, a - b, a * b)]
        if b == 0:
            division = ["error"] * 4
        elif a == MIN and b == -1:
            division = ["error", 0, "error", 0]
        else:
            remainder = a % abs(b)
            division = [a // b, a % b, (a - remainder) // b, remainder]
        yield f"math,{a},{b}", fields(*saturated, *division)


def encodings(rng, samples):
    data = [
        b"", b"\0", b"\r\n", b"\x7f", b"\x80", b"\xff", b"\xc0\x80", b"\xed\xa0\x80",
        b"\xf4\x8f\xbf\xbf", b"\xf4\x90\x80\x80", "e\u0301 🐦".encode(), bytes(range(256)),
    ]
    data.extend(rng.randbytes(i) for i in range(1, 66))
    data.extend(rng.randbytes(rng.randrange(257)) for _ in range(samples))
    for buf in data:
        try:
            buf.decode("utf8")
            valid = True
        except UnicodeDecodeError:
            valid = False
        # Prefix the hex field so even the empty input survives splitting.
        yield "codes,x" + buf.hex().upper(), fields(
            buf.hex(), base64.b32encode(buf).decode(), base64.b64encode(buf).decode(),
            base64.urlsafe_b64encode(buf).decode().rstrip("="), quote_from_bytes(buf, safe=""), valid
        )


def words(rng, samples):
    for buf in [b"\0" * 9, b"\xff" * 9, bytes(range(9))] + [rng.randbytes(9) for _ in range(samples)]:
        yield "words," + buf.hex(), fields(
            *(struct.unpack_from(fmt, buf, 1)[0] for fmt in ("<h", ">I", "<q", ">Q"))
        )


def packets(rng, samples):
    # Decode arbitrary wire bytes first. A pack/unpack round trip alone
    # misses two implementations that agree on the wrong field offsets.
    def field(value):
        if isinstance(value, bytes):
            return "x" + value.hex()
        if isinstance(value, float):
            return "d" + str(struct.unpack(">Q", struct.pack(">d", value))[0])
        return fields(value)

    def formats():
        fixtures = ["", ">", "!0s0B", "=0I3x2?0s", "2s0s1s", "@BHi", "<2h 3H 2Q"]
        for prefix in "<>!":
            fixtures.extend((prefix + "bB?hHiIqQd", prefix + "xq5sI0x3d"))
        for fmt in fixtures:
            for fill in (b"\0", b"\xff"):
                yield fmt, fill, True
        for index in range(samples):
            fmt = rng.choice(("", "@", "=", "<", ">", "!")) + "".join(
                rng.choice(("", "0", "1", "2", "3", "12")) + rng.choice("bB?hHiIqQdxs")
                for _ in range(rng.randint(1, 7))
            )
            yield fmt, None, index % 16 == 0

    for fmt, fill, test_size in formats():
        # Finch always packs fields consecutively. Even @ has no alignment
        # padding, and all supported hosts use little endian.
        spec = fmt if fmt.startswith(("<", ">", "!", "=")) else "<" + fmt.lstrip("@")
        size = struct.calcsize(spec)
        wire = rng.randbytes(size) if fill is None else fill * size
        values = struct.unpack(spec, wire)
        canonical = struct.pack(spec, *values)
        prefix = f"packet,f{fmt},x"
        yield prefix + wire.hex(), fields(size, "x" + canonical.hex(), *(field(v) for v in values))
        if test_size:
            for other in (wire + b"\0", wire[:-1]):
                if len(other) != size:
                    yield prefix + other.hex(), fields("size", size, len(other))


def varints(rng, samples):
    # Produce unsigned base-128 digits with division. The low bit alternates
    # between the positive and negative sides of the signed number line.
    def encode(value):
        buf = bytearray()
        while value >= 128:
            value, digit = divmod(value, 128)
            buf.append(digit + 128)
        buf.append(value)
        return bytes(buf)

    def valid(value, width):
        signed = value // 2 if value % 2 == 0 else -(value // 2) - 1
        return fields(width, value, signed, encode(value).hex())

    edges = {0, 1, 2**64 - 1}
    for bit in range(7, 64, 7):
        edges.update(range(2**bit - 2, 2**bit + 2))
    for value in itertools.chain(sorted(edges), (rng.getrandbits(64) for _ in range(samples))):
        wire = encode(value)
        yield "varint,x" + wire.hex() + "42", valid(value, len(wire))

    for width in range(10):
        prefix = b"\x80" * width
        yield "varint,x" + prefix.hex(), "eof"
        yield "varint,x" + prefix.hex() + "00", valid(0, width + 1)
    # At byte ten only bit 63 remains. An eleventh byte must not help.
    for last in range(2, 256):
        yield "varint,x" + "ff" * 9 + f"{last:02x}00", "overflow"


def floats(rng, samples):
    literals = [
        "0", "-0", "+0.0", "1e-6000", "-1e-6000", "3e-324", "1.5e-45",
        "1.1754943508222875e-38", "2.2250738585072014e-308", "1.7976931348623157e308",
        "-1e6000", "1.7976931348623159e308", "9007199254740993", "1.000000059604644775390625",
    ]
    literals.extend(f"{rng.randint(MIN, MAX)}e{rng.randint(-350, 300)}" for _ in range(samples))
    for text in literals:
        wide = float(text)
        if not math.isfinite(wide):
            yield "float," + text, "error"
            continue
        try:
            packed = struct.pack(">f", wide)
        except OverflowError:
            packed = struct.pack(">f", math.copysign(math.inf, wide))
        widened = struct.unpack(">f", packed)[0]
        yield "float," + text, fields(
            *(int.from_bytes(b, "big") for b in (struct.pack(">d", wide), packed, struct.pack(">d", widened)))
        )


def formats(rng, samples):
    # Give both programs identical bits. Include exact ties, negative zero,
    # the change of exponent notation and the largest finite binary64.
    examples = [0.0, -0.0, 0.125, -1.125, 0.875, 9.99995, 99999.5, 0.0000999995,
                sys.float_info.max, sys.float_info.min, math.ulp(0.0), math.inf, -math.inf, math.nan]
    wires = itertools.chain((struct.pack(">d", n) for n in examples),
                            (rng.randbytes(8) for _ in range(samples)))
    for wire in wires:
        x = struct.unpack(">d", wire)[0]
        n = int.from_bytes(wire, "big", signed=True)
        u = int.from_bytes(wire, "big")
        # Finch rounds a percentage once. Python float formatting multiplies
        # by 100 first, so use the exact decimal expansion for this field.
        if math.isfinite(x):
            with decimal.localcontext() as ctx:
                ctx.prec = 1100
                percent = format(decimal.Decimal.from_float(x) * 100, ".2f") + "%"
        else:
            percent = format(x, ".2%")
        yield "format," + wire.hex(), fields(
            f"{n:+024,d}", f"{u:#022_x}", f"{x:,.3f}", f"{x:+.4E}", f"{x:.5g}", percent
        )


def comparisons(rng, samples):
    # Use the wire representation so NaNs and signed zero reach the operators
    # unchanged. Decimal parsing and binary32 narrowing have a separate suite.
    positive = (0.0, math.ulp(0.0), sys.float_info.min, 0.3, 0.1 + 0.2, 1.0,
                math.nextafter(1.0, math.inf), sys.float_info.max, math.inf, math.nan)
    edges = positive + tuple(-x for x in positive)
    pairs = itertools.chain(
        itertools.product(edges, repeat=2),
        (struct.unpack(">dd", rng.randbytes(16)) for _ in range(samples)),
    )
    for a, b in pairs:
        gap = abs(a - b)
        # Try both sides of the inclusive boundary, even for subnormals.
        epsilons = {0.0}
        if math.isfinite(gap) and gap:
            epsilons.update((math.nextafter(gap, 0.0), gap))
        for epsilon in sorted(epsilons):
            # isclose considers equal infinities close. Finch compares the
            # absolute difference, which is NaN for that pair.
            close = math.isfinite(a) and math.isfinite(b) and math.isclose(
                a, b, rel_tol=0.0, abs_tol=epsilon
            )
            wire = struct.pack(">ddd", a, b, epsilon)
            yield f"compare,{wire.hex()}", fields(a == b, a != b, a < b, a <= b, a > b, a >= b, close)


def decimals(rng, samples):
    # Round once after division. Precision covers the entire coefficient
    # of each input and enough digits to distinguish a tie from either side.
    modes = (decimal.ROUND_HALF_EVEN, decimal.ROUND_HALF_UP, decimal.ROUND_DOWN,
             decimal.ROUND_FLOOR, decimal.ROUND_CEILING)
    trials = [
        ("0.00", "0", 2), ("-0.10", "0.1", 3), ("1.20", "1.2", 1),
        ("2.5", "2", 0), ("-3.5", "-2", 0), ("-1.245", "1", 2),
        ("15", "-3", -1), ("-25", "2.5", -1), ("5", "2", 0),
        ("3e14", "-7.09e-14", 9), ("999999.9995", "8", 3),
        ("2.49999999999999999999", "1", 0), ("2.50000000000000000001", "1", 0),
    ]

    def value():
        return f"{rng.randint(-10**20, 10**20)}e{rng.randint(-18, 18)}"

    def plain(n):
        # Finch has a single zero sign. Preserve the requested scale.
        return format(n.copy_abs() if n.is_zero() else n, "f")

    fixed = len(trials)
    trials.extend((value(), value(), rng.randint(-10, 12)) for _ in range(samples))
    with decimal.localcontext() as ctx:
        ctx.prec = 160
        for i, (a, b, scale) in enumerate(trials):
            x, y = decimal.Decimal(a), decimal.Decimal(b)
            unit = decimal.Decimal(1).scaleb(-scale)
            exact = [plain(z.normalize()) for z in (x + y, x - y, x * y)]
            for k in range(len(modes)) if i < fixed else (rng.randrange(len(modes)),):
                rounded = plain(x.quantize(unit, rounding=modes[k]))
                ratio = "error" if y.is_zero() else plain((x / y).quantize(unit, rounding=modes[k]))
                yield f"decimal,{a},{b},{scale},{k}", fields(x < y, x == y, *exact, rounded, ratio)


def steps(rng, samples):
    # Limit pulls, not interval width. Even MAX - MIN does not fit in a Finch Int.
    def prefix(start, stop, step):
        return list(itertools.islice(range(start, stop, step), 6)) if step else []

    intervals = [(MIN, MIN), (0, 1), (MAX - 2, MAX), (MIN, MIN + 7), (MIN, MAX), (-7, 6)]
    trials = [(a, b, n) for a, b in intervals for n in (0, 1, 2, 3, 1 << 62, MAX)]
    for _ in range(samples):
        a = rng.randint(MIN, MAX)
        b = min(MAX, a + rng.randint(0, 256))
        trials.append((a, b, rng.randint(1, 55)))
    for a, b, n in trials:
        forward = prefix(a, b + 1, n)
        reverse = prefix(b - 1, a - 1, -n)
        result = fields(*(",".join(map(str, part)) for part in (forward[:2], forward[2:], reverse)))
        yield f"step,{a},{b},{n}", result


def encoded(text):
    return "x" + text.encode("utf-8").hex()


def paths(rng, samples):
    parts = ["", ".", "..", "...", ".profile", "d.", "..é", "a..b", "bird", "a b", "羽.txt", "e\u0301"]
    names = ["", "/", "//", "../..", "///../a//b.c/", ".../", "bird/a./.e", "/..//.config.d"]
    names.extend("/".join(rng.choices(parts, k=rng.randrange(1, 12))) for _ in range(samples))
    for name in names:
        # Finch collapses all repeated slashes. POSIX permits treating exactly
        # two initial slashes specially. Neither operation consults the disk.
        compact = ("/" if name.startswith("/") else "") + "/".join(filter(None, name.split("/")))
        directory, leaf = posixpath.split(compact)
        parts = [posixpath.normpath(compact), directory, leaf, *posixpath.splitext(leaf)]
        yield "path," + encoded(name), fields(*map(encoded, parts))


def arguments(rng, samples):
    tokens = ["", "  ", "\t", ".", "🪶", "a'́b", "two words", '"', "'", "\\", "€", "a,b", "x;y", "ab'cd"]
    commands = [r'''abc""'def'  ''  ""''', r'''a\ b "c\ d" e''f''', "'α'β''γ", "", "  \t", "''"]
    commands.extend(shlex.join(rng.choices(tokens, k=rng.randrange(1, 12))) for _ in range(samples))
    for line in commands:
        yield "args," + encoded(line), fields(*map(encoded, shlex.split(line)))


def records(rng, samples):
    tokens = ["", " ", "π", "a,b", '"', '"́a', "a\nb", "\r\n", "e\u0301", "a\rb", "\0", "尾", "🐦"]
    tables = [[], [[""]], [["", ""]], [["a\r\nb", ""], ["", "c"]]]
    for _ in range(samples):
        width = rng.randint(1, 4)
        tables.append([rng.choices(tokens, k=width) for _ in range(rng.randint(1, 5))])
    for rows in tables:
        dest = StringIO(newline="")
        csv.writer(dest).writerows(rows)
        doc = dest.getvalue()
        expected = fields(*(",".join(map(encoded, row)) for row in rows))
        for text in (doc, doc.removesuffix("\r\n")) if doc else ("",):
            yield "csv," + encoded(text), expected


def lines(rng, samples):
    # Binary iteration stops at LF only. Remove one CR only as part of CRLF.
    # Check the original wire bytes too, even for a line that failed to decode.
    packets = [
        b"", b"\n\n", b"\r", b"\r\n\r\r\nend\r", b"\xff\nok\n", b"\xc2\n\x80\n",
        b"a" * 4095 + b"\r\nnext\n", b"a" * 4096 + b"\n",
        b"b" * 4094 + "🪶\n".encode(),
    ]
    fragments = [
        b"\n", b"\r\n", b"\r", b"\x00", b"x", "桃".encode(), "🪶".encode(),
        "e\u0301".encode(), "\u2028".encode(), b"\xff", b"\xe2\x82", b"\xac",
    ]
    packets.extend(b"".join(rng.choices(fragments, k=rng.randrange(32))) for _ in range(samples))
    for data in packets:
        expected = []
        for raw in BytesIO(data):
            payload = raw[:-2] if raw.endswith(b"\r\n") else raw.removesuffix(b"\n")
            try:
                result = encoded(payload.decode("utf-8"))
            except UnicodeDecodeError:
                result = "invalid"
            expected.append(result + "/" + raw.hex())
        yield "lines,x" + data.hex(), fields(*expected)


def links(rng, samples):
    # Compare only the common hierarchical subset. Finch preserves empty
    # path segments and empty query delimiters that urljoin can discard.
    base = "https://example.test/flight/day/notes?order=asc"
    refs = [".", "..", "../" * 64 + "home", "%2e%2e/wing", "list?q=/../tail", "#/./../x"]
    parts = [".", "..", "a", ".b", "b.", "..a", "c..", "a;b", "a%2Fb", "%2E"]
    refs.extend("/".join(rng.choices(parts, k=rng.randint(1, 10))) for _ in range(samples))
    for ref in refs:
        yield f"link,{encoded(base)},{encoded(ref)}", urljoin(base, ref)


def compressed(rng, samples):
    payloads = [b"", b"\0", b"wing", b"owl" * 1000, bytes(range(256))]
    payloads.extend(rng.randbytes(rng.randrange(150)) for _ in range(samples))
    for i, data in enumerate(payloads):
        level = i % 10
        mid = len(data) // 2
        # Compress the halves independently. Even an empty final member
        # has a header and trailer which the reader must consume and check.
        members = [gzip.compress(part, compresslevel=level, mtime=0) for part in (data[:mid], data[mid:])]
        raw = zlib.compressobj(level, wbits=-15)
        streams = {
            "gzip": b"".join(members),
            "deflate": raw.compress(data) + raw.flush(),
            "zlib": zlib.compress(data, level),
        }
        for kind, wire in streams.items():
            yield f"unpack,{kind},{wire.hex()},{len(data)}", "x" + data.hex()
            if data:
                yield f"unpack,{kind},{wire.hex()},{len(data) - 1}", "limit"
        yield f"unpack,gzip,{streams['gzip'][:-1].hex()},{len(data)}", "error"


def json_text(rng, samples):
    scalars = ['"', "\\", "\0", "\r", "\n", "\t", "🐦", "\U0010ffff", "é", "\u0301", "\u2028"]
    strings = ["", "".join(chr(i) for i in range(32)), "".join(scalars)]
    strings.extend("".join(rng.choices(scalars, k=rng.randrange(32))) for _ in range(samples))
    for text in strings:
        for escape in (True, False):
            wire = json.dumps(text, ensure_ascii=escape)
            yield "json," + encoded(wire), encoded(text)


def matches(rng, samples):
    # Python indexes Unicode code points. Finch reports UTF-8 byte offsets.
    patterns = ["", ".", "[abc]+", "[^x]+", "a|🐦", "x{1,3}"]
    pieces = ["a", "b", "c", "x", "é", "e\u0301", "🐦", "\n", "\0", "👩🏽‍💻"]
    texts = ["", "".join(pieces)]
    texts.extend("".join(rng.choices(pieces, k=rng.randrange(16))) for _ in range(samples))
    for i, text in enumerate(texts):
        offsets = [0, *itertools.accumulate(len(c.encode()) for c in text)]
        for pattern in patterns if i < 2 else (rng.choice(patterns),):
            spans = (f"{offsets[m.start()]}-{offsets[m.end()]}" for m in re.finditer(pattern, text))
            yield f"regex,{encoded(pattern)},{encoded(text)}", " ".join(spans)


def containers(rng, samples):
    # Compare persistent Finch values and independent iterators against Python lists.
    fixed = ("--?>>>", "~?A~-?-?-?", "A~B-C[->D->>]?--", "AB[~C-]>D]-->>>")
    random_steps = ("".join(rng.choices("ABC~~---?[]>", k=rng.randint(1, 80)))
                    for _ in range(samples))
    for steps in itertools.chain(fixed, random_steps):
        queue, stack, saved, log = [], [], ([], []), []
        fifo, lifo = iter(()), iter(())
        for step in steps:
            if step == "-":
                log.extend((queue.pop(0), stack.pop()) if queue else ("-", "-"))
            elif step == "?":
                log.extend((queue[0], stack[-1]) if queue else ("-", "-"))
            elif step == "[":
                saved = queue.copy(), stack.copy()
                fifo, lifo = iter(saved[0]), reversed(saved[1])
            elif step == "]":
                queue, stack = saved[0].copy(), saved[1].copy()
            elif step == ">":
                log.extend((next(fifo, "-"), next(lifo, "-")))
            else:
                queue.append(step)
                stack.append(step)
        yield f"containers,{steps}", "|".join(map("".join, (log, queue, reversed(stack))))


def array_edits(rng, samples):
    # Each character is one slot, including ~ for a stored nil. Finch
    # clamps insertions at both ends and ignores an out-of-range removal.
    fixed = [
        ("", MIN, "~", 0, 0), ("A", MAX, "B", 1, 1), ("~A", -1, "C", 0, 2),
        ("A~", 0, "~", 0, 1), ("A~C", 1, "B", 1, 2), ("A~C", 2, "~", 1, 3),
        ("AB", 2, "C", 1, 2),
    ]

    def random_edit():
        n = rng.randrange(65)
        text = "".join(rng.choices("ABC~", k=n))
        start, end = sorted((rng.randrange(n + 1), rng.randrange(n + 1)))
        return text, rng.randint(-2, n + 2), rng.choice("XYZ~"), start, end

    edits = (random_edit() for _ in range(samples))
    for text, index, value, start, end in itertools.chain(fixed, edits):
        at = min(max(index, 0), len(text))
        inserted = text[:at] + value + text[at:]
        removed = changed = text
        if 0 <= index < len(text):
            removed = text[:index] + text[index + 1:]
            changed = text[:index] + value + text[index + 1:]
        expected = (inserted, removed, changed, changed[:-1], text[start:end], text * 2, text)
        yield f"array,x{text},{index},{value},{start},{end}", "|".join(expected)


def dictionaries(rng, samples):
    # A letter stores itself, ~ stores None, - removes and ? reads. The
    # rest of a step is its key. Brackets save and restore the whole map.
    keys = ("", "a", "A", "aa", "00", *map(str, range(24)))
    fixed = [
        ("?", "A", "[", "~", "?", "-", "]", "?"),
        ("Aa", "AA", "Aaa", "[", "Ba", "~A", "-aa", "?a", "?A", "?aa"),
        [*("A" + k for k in keys), "[", *("-" + k for k in keys[1:]), "]", "~0", "?00"],
    ]

    def random_steps():
        for op in rng.choices("ABC~~---??[]", k=rng.randint(1, 80)):
            yield op if op in "[]" else op + rng.choice(keys)

    def read(table, key):
        if key not in table:
            return "-"
        return "~" if table[key] is None else table[key]

    def state(table):
        return fields(len(table), *(f"{k}={read(table, k)}" for k in sorted(table)))

    for edits in itertools.chain(fixed, (list(random_steps()) for _ in range(samples))):
        current, saved, log = {}, {}, []
        for step in edits:
            if step == "[":
                saved = current.copy()
            elif step == "]":
                current = saved.copy()
            else:
                op, key = step[0], step[1:]
                if op == "-":
                    current.pop(key, None)
                elif op != "?":
                    current[key] = None if op == "~" else op
                log.extend((read(current, key), read(saved, key)))
        yield "dict," + ",".join(edits), "|".join(("".join(log), state(current), state(saved)))


def grouping(rng, samples):
    # ASCII word lengths agree in both languages. Prefix even the empty
    # word with x so a trailing empty field survives splitting.
    fixed = [
        [], [""], ["red", "", "A", "bee", "red", "a", ""],
        ["owl"] * 128, ["a" * n for n in range(17)],
    ]

    def random_words():
        return ["".join(rng.choices("abAB09", k=rng.randrange(10)))
                for _ in range(rng.randrange(65))]

    for items in itertools.chain(fixed, (random_words() for _ in range(samples))):
        groups, positions = {}, {}
        for index, word in enumerate(items):
            groups.setdefault(len(word), []).append(word)
            positions.setdefault(len(word), []).append(str(index))
        buckets = [f"{n}={','.join(groups[n])}@{','.join(positions[n])}" for n in sorted(groups)]
        spec = ",".join(["group", *("x" + word for word in items)])
        yield spec, "|".join([str(len(groups)), *buckets])


SUITES = (
    dates, addresses, arithmetic, encodings, words, packets, varints, floats, formats,
    comparisons, decimals, steps, containers, array_edits, dictionaries, grouping,
    paths, arguments, records, lines, links, compressed, json_text, matches,
)


def check_batch(exe, batch):
    inputs = [spec for spec, _ in batch]
    try:
        run = subprocess.run(
            [exe, *inputs], text=True, capture_output=True, timeout=30, check=True
        )
        answers = run.stdout.splitlines()
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired) as error:
        # Narrow a crash or timeout to one input, retaining failures that only
        # appear in combination. Always fail on the original abnormal exit.
        if len(batch) > 1:
            mid = len(batch) // 2
            check_batch(exe, batch[:mid])
            check_batch(exe, batch[mid:])
        sys.exit(f"{exe.name} failed for {inputs!r}\n{error.stderr}")
    if len(answers) != len(batch) or run.stderr:
        sys.exit(f"{exe.name} unexpected output for {inputs!r}\n{run.stdout}\n{run.stderr}")
    for (spec, expected), actual in zip(batch, answers):
        if actual != expected:
            sys.exit(f"{exe.name} {spec}\nexpected {expected!r}\nreceived {actual!r}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--seed", default="finch-1")
    parser.add_argument("--samples", type=int, default=256)
    parser.add_argument("--suite", choices=[f.__name__ for f in SUITES])
    options = parser.parse_args()
    runtime = options.runtime_lib or options.compiler.with_name("libfinch_rt.a")
    if not options.compiler.is_file() or not runtime.is_file():
        parser.error("Build finchc and finch-rt first or specify --compiler and --runtime-lib")
    if options.samples < 0:
        parser.error("Use a nonnegative number of samples")
    cases = []
    counts = Counter()
    for suite in SUITES:
        if options.suite and suite.__name__ != options.suite:
            continue
        rng = random.Random(f"{options.seed}/{suite.__name__}")
        for item in suite(rng, options.samples):
            cases.append(item)
            counts[suite.__name__] += 1
    print(f"Seed {options.seed}, {len(cases)} cases {dict(counts)}", flush=True)
    with tempfile.TemporaryDirectory() as tmp:
        for profile, flags in (("debug", []), ("release", ["--release"])):
            exe = Path(tmp) / profile
            subprocess.run([
                options.compiler, "build", SOURCE, "--runtime-lib", runtime,
                "-o", exe, *flags,
            ], check=True, timeout=180)
            for start in range(0, len(cases), 64):
                check_batch(exe, cases[start:start + 64])
            print(f"{profile} passed all {len(cases)} cases", flush=True)


if __name__ == "__main__":
    main()
