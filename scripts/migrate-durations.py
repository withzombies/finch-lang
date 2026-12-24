#!/usr/bin/env python3
"""Move Finch programs from times in milliseconds to `time.Duration`.

usage: migrate-durations.py [--check] PATH...

Changes `.finch` files, Finch code in Markdown and Finch programs inside Rust strings.
`tasks.sleep(milliseconds: 250)` becomes `tasks.sleep(time.Duration.milliseconds(250))`,
and a file that needs `import time` gets it. What needs a decision is printed as
`path:line: reason`. Running it again changes nothing. `--check` writes no file.

It changes a call by its name and label. If the program declares a function with the same
name and label itself, the call stays as it is and is listed.
"""
import argparse, os, re, sys
from bisect import bisect_right
from collections import Counter
from pathlib import Path

SKIPPED = {"target", ".git", ".finch-cache", "node_modules", "book", "archive", "rfcs"}
# These show the old forms on purpose.
KEPT = {"durations.md", "durations.rs", "migrate-durations.py", "test-migrate-durations.py"}

PLAIN, OPTIONAL = "plain", "optional"
NO_LIMIT = "0 meant no limit"

# (function, old label): (new label, kind, what 0 meant). An empty label is positional.
# An optional argument takes `nil` for no limit and `.some(...)` for a limit.
CALLS = {
    ("sleep", "milliseconds"): ("", PLAIN, None),
    ("withTimeout", "milliseconds"): ("", PLAIN, None),
    ("withPermit", "waitingAtMost"): ("waitingAtMost", PLAIN, None),
    ("batched", "flushAfterMs"): ("flushAfter", PLAIN, NO_LIMIT),
    ("waitingAtMost", "milliseconds"): ("", PLAIN, None),
    ("openingAtMost", "milliseconds"): ("", PLAIN, None),
    ("replacingAfter", "milliseconds"): ("", PLAIN, None),
    ("pingingAfterIdle", "milliseconds"): ("", PLAIN, None),
    ("checkDriver", "withinMilliseconds"): ("within", PLAIN, None),
    ("waitWithTimeout", "timeoutMs"): ("", PLAIN, None),
    ("pipeline", "timeoutMs"): ("timeout", OPTIONAL, NO_LIMIT),
    ("bind", "graceMs"): ("grace", PLAIN, None),
    ("bind", "readTimeoutMs"): ("readTimeout", OPTIONAL, NO_LIMIT),
    ("bind", "bodyTimeoutMs"): ("bodyTimeout", OPTIONAL, NO_LIMIT),
    ("bind", "writeTimeoutMs"): ("writeTimeout", OPTIONAL, NO_LIMIT),
    ("bind", "dropWithinMs"): ("dropWithin", PLAIN, None),
    ("Options", "timeoutMs"): ("timeout", PLAIN, None),
    ("AcceptOptions", "pingIntervalMs"): ("pingInterval", OPTIONAL, "0 meant no pings"),
    ("connect", "timeoutMs"): ("timeout", PLAIN, None),
    ("lookup", "timeoutMs"): ("timeout", PLAIN, None),
    ("query", "timeoutMs"): ("timeout", PLAIN, None),
    ("watchOnce", "timeoutMs"): ("timeout", PLAIN, None),
    ("poll", "timeoutMs"): ("timeout", PLAIN, None),
    ("batches", "pollIntervalMs"): ("pollInterval", PLAIN, None),
    ("eventStream", "pollIntervalMs"): ("pollInterval", PLAIN, None),
    ("watchPull", "pollIntervalMs"): ("pollInterval", PLAIN, None),
    ("RetryPolicy", "delayMs"): ("delay", PLAIN, None),
    ("fixed", "delayMs"): ("delay", PLAIN, None),
    ("retry", "delayMs"): ("delay", PLAIN, None),
    ("withRetries", "delayMs"): ("delay", PLAIN, None),
    ("resilientClient", "delayMs"): ("delay", PLAIN, None),
    ("RetryingTransport", "delayMs"): ("delay", PLAIN, None),
    ("relayWire", "silenceMs"): ("silence", PLAIN, None),
}
SECONDS = {("setEx", "seconds"): "expiringAfter", ("advanceClock", "seconds"): "by"}
# Traits that a program can implement. Their declarations change too.
REQUIREMENTS = {("lookup", "timeoutMs"), ("poll", "timeoutMs")}
# Methods with one unlabeled number: new name, and what 0 meant.
METHODS = {"withTimeoutMs": ("withTimeout", NO_LIMIT), "timeoutMs": ("timeout", NO_LIMIT)}
READERS = {"elapsedMillis": "elapsed", "durationMillis": "duration"}
FIELDS = re.compile(r"\.(timeoutMs|delayMs|pingIntervalMs)\b(?!\s*\()|\.waitLimit\s*(?:[-+*/<>}]|[!=]=\s*\d)|\bdefault(?:Wait|Open)Millis\b")
NAMES = "|".join(sorted({n for n, _ in [*CALLS, *SECONDS]} | {*METHODS, *READERS, "durationMs", "remainingMilliseconds", "timedOut"}, key=len, reverse=True))
CALL = re.compile(rf"(?<![\w])({NAMES})\(")
LABEL = re.compile(r"\s*([A-Za-z_]\w*):(?!:)\s*")
NUMBER = re.compile(r"-?\d[\d_]*$")


def grouped(n):
    return f"{n:_}" if n >= 10_000 else str(n)


def written(value, unit=1):
    """The factory call for a literal number of milliseconds, in its largest whole unit."""
    n = int(value.replace("_", "")) * unit
    if n <= 0:
        return "zero"
    for size, name in ((3_600_000, "hours"), (60_000, "minutes"), (1000, "seconds"), (1, "milliseconds")):
        if n % size == 0:
            return f"{name}({grouped(n // size)})"


def end_of_string(text, i):
    """The index after the string that starts at `i`, which may contain nested ones."""
    escaped = text[i] == "\\"
    quote = '\\"' if escaped else '"'
    formatted = i > 0 and text[i - 1] == "f"
    i += len(quote)
    depth = 0
    while i < len(text):
        if text.startswith(quote, i):
            if depth == 0:
                return i + len(quote)
            i = end_of_string(text, i)
            continue
        if text[i] == "\\":
            i += 2
            continue
        if formatted and text[i] == "{":
            if text.startswith("{{", i) and depth == 0:
                i += 2
                continue
            depth += 1
        elif formatted and text[i] == "}" and depth:
            depth -= 1
        i += 1
    raise ValueError


def arguments(text, i):
    """The (start, end) of each argument of the call whose `(` is before `i`, and its end."""
    found, start, depth, limit = [], i, 0, min(len(text), i + 20_000)
    while i < limit:
        c = text[i]
        if c == '"' or text.startswith('\\"', i):
            i = end_of_string(text, i)
            continue
        if text.startswith("//", i):
            i = text.find("\n", i)
            if i < 0:
                break
            continue
        if c in "([{":
            depth += 1
        elif c in ")]}":
            if depth == 0:
                if c != ")":
                    break
                if text[start:i].strip():
                    found.append((start, i))
                return found, i
            depth -= 1
        elif c == "," and depth == 0:
            found.append((start, i))
            start = i + 1
        i += 1
    raise ValueError


class Source:
    """One text with its edits. `scopes` are the programs in it: (start, end, kind)."""

    def __init__(self, path, text, declared):
        self.path, self.text, self.declared = path, text, declared
        self.lines = [0] + [m.end() for m in re.finditer("\n", text)]
        self.edits, self.notes, self.changed = [], [], Counter()

    def in_prose(self, at):
        """Whether `at` is in a sentence of a comment or guide, not in code."""
        return False

    def note(self, at, reason):
        line = bisect_right(self.lines, at)
        code = self.text[self.lines[line - 1]:].split("\n", 1)[0].strip()
        self.notes.append((line, f"{reason}: {code[:110]}"))

    def edit(self, start, end, new):
        self.edits.append((start, end, new))

    def is_declaration(self, at):
        return re.search(r"\bfunc\s+$", self.text[max(0, at - 40):at]) is not None

    def value(self, start, end, unit=1, optional=False):
        """Wrap the number between `start` and `end` in a factory. Returns True if it names `Duration`."""
        raw = self.text[start:end]
        new = raw.strip()
        start += len(raw) - len(raw.lstrip())
        end = start + len(new)
        opening, closing = (".some(", ")") if optional else ("", "")
        # A number that came from a `Duration` is one again.
        whole = re.fullmatch(r"([\w.]+(?:\([^()]*\))?)\.asMilliseconds\(\)", new)
        if whole and unit == 1 and "asMilliseconds" not in self.declared:
            self.edit(start, end, f"{opening}{whole[1]}{closing}")
            return False
        duration = self.type_at(start)
        if NUMBER.match(new):
            self.edit(start, end, f"{opening}{duration}.{written(new, unit)}{closing}")
        else:
            name = "seconds" if unit == 1000 else "milliseconds"
            self.edit(start, start, f"{opening}{duration}.{name}(")
            self.edit(end, end, ")" + closing)
        return True

    def valid_reader_args(self, name, args):
        if name == "durationMillis":
            return not args
        if name == "elapsedMillis":
            if not args:
                return True
            if len(args) == 1:
                m = LABEL.match(self.text, args[0][0], args[0][1])
                return m is not None and m[1] == "since"
            return False
        return False

    def scan(self, inside=None):
        for m in re.finditer(r"\bDuration\.zero(\(\))", self.text):
            if inside is None or inside(m.start()):
                self.edit(*m.span(1), "")
                self.changed[m.start()] = 0
        for m in CALL.finditer(self.text):
            if inside is not None and not inside(m.start()):
                continue
            name, at, open_ = m[1], m.start(), m.end()
            before = self.text[max(0, at - 30):at]
            receiver = re.search(r"([\w)\]}?]*)\.\s*$", before)
            try:
                args, close = arguments(self.text, open_)
            except ValueError:
                if any(f"{label}:" in self.text[open_:open_ + 200].split("\n")[0] for n, label in [*CALLS, *SECONDS] if n == name):
                    self.note(at, "cannot read this call")
                continue
            if name == "sleep" and receiver and receiver[1] != "tasks":
                if "milliseconds:" in self.text[open_:close]:
                    self.note(at, "a `sleep` of the program itself")
                continue
            if name in METHODS and receiver and len(args) == 1 and not LABEL.match(self.text, args[0][0], args[0][1]):
                self.method(name, at, open_, args[0], close)
            elif name in READERS and receiver and name not in self.declared and self.valid_reader_args(name, args):
                self.edit(at, open_ - 1, READERS[name])
                if not self.in_prose(at):
                    self.edit(close + 1, close + 1, ".asMilliseconds()")
                self.changed[at] = 0
            elif name == "durationMs" and len(args) == 1 and name not in self.declared and not self.is_declaration(at):
                self.edit(at, open_ - 1, "duration")
                self.changed[at] = 1 if self.value(*args[0]) else 0
            elif name == "remainingMilliseconds" and not args and not self.is_declaration(at) and name not in self.declared:
                self.remaining(at, open_, close)
            elif name == "timedOut" and len(args) == 1 and NUMBER.match(self.text[slice(*args[0])].strip()):
                line = self.text[self.text.rfind("\n", 0, at) + 1:at]
                if re.search(r"\bcase\b[^=]*$", line):
                    self.note(at, "a pattern cannot hold a `Duration`. Bind it and compare")
                    continue
                self.changed[at] = 1 if self.value(*args[0]) else 0
            elif name == "timedOut" and len(args) == 1 and re.fullmatch(r"\s*(?:let )?[a-z]\w*\s*", self.text[slice(*args[0])]):
                line = self.text[self.text.rfind("\n", 0, at) + 1:at]
                if re.search(r"\bcase\b[^=]*$", line) and re.search(r"\bprocess\b", self.text) and not self.is_declaration(at):
                    self.note(at, "this is a `Duration` now, and a text shows it as `50ms`")
            else:
                for start, end in args:
                    self.argument(name, at, start, end)
        for m in FIELDS.finditer(self.text):
            # A field of the program itself keeps its number.
            if (inside is None or inside(m.start())) and ("", m[1]) not in self.declared:
                self.note(m.start(), "this may hold a time that is a `Duration` now")

    def touch(self, at):
        self.changed[at] = 1

    def method(self, name, at, open_, arg, close):
        new, zero = METHODS[name]
        value = self.text[slice(*arg)].strip()
        if name in self.declared:
            return self.note(at, f"the program declares `{name}` itself")
        if value.startswith("-"):
            return self.note(at, "a `Duration` cannot be negative")
        if NUMBER.match(value) and written(value) == "zero":
            if name == "withTimeoutMs":
                self.edit(at, close + 1, "withoutTimeout()")
                self.changed[at] = 0
            else:
                self.note(at, f"{zero}. Leave out this call")
            return
        self.edit(at, open_ - 1, new)
        self.changed[at] = 1 if self.value(*arg) else 0
        if not NUMBER.match(value):
            self.note(at, f"{zero}. Can the value be 0 here")

    def remaining(self, at, open_, close):
        self.edit(at, open_ - 1, "remainingTime")
        zero = re.compile(r"\s*[!=]=\s*(\.some\(0\)|0\b)").match(self.text, close + 1)
        if zero:
            self.touch(at)
            self.edit(zero.start(1), zero.end(1), f".some({self.type_at(at)}.zero)")
        else:
            self.changed[at] = 0
            whole = re.compile(r"\s*(\.is(Some|None)\b|[!=]=\s*nil\b)").match(self.text, close + 1)
            if not whole and not self.in_prose(at):
                self.edit(close + 1, close + 1, ".map({ left in left.asMilliseconds() })")

    def argument(self, name, at, start, end):
        m = LABEL.match(self.text, start, end)
        if not m:
            return
        key = (name, m[1])
        value = self.text[m.end():end].strip()
        label = (m.start(1), m.end())
        if key in SECONDS:
            if value == "Int" or key in self.declared:
                return
            self.edit(*label, f"{SECONDS[key]}: ")
            self.changed[at] = 1 if self.value(m.end(), end, 1000) else 0
            return
        if key not in CALLS:
            return
        new, kind, zero = CALLS[key]
        if self.is_declaration(at):
            if key in REQUIREMENTS and value == "Int":
                int_match = re.search(r"Int\b", self.text[m.end():end])
                if int_match:
                    self.edit(label[0], m.end() + int_match.end(), f"{new}: {self.type_at(at)}")
                    self.touch(at)
                    self.note(at, "the body still uses `timeoutMs` as a number")
            return
        if key in self.declared and key not in REQUIREMENTS:
            return self.note(at, f"the program declares `{name}({m[1]}:)` itself")
        if value == "Int":  # `poll(timeoutMs: Int)` in a text
            return self.edit(label[0], end, f"{new or '_'}: {self.type_at(at)}{'?' if kind == OPTIONAL else ''}")
        if not value:  # `poll(timeoutMs:)` in a text
            return self.edit(*label, f"{new}:" if new else "_:")
        if value.startswith("_"):  # `sleep(milliseconds: _)` in a text
            return self.edit(*label, f"{new}: " if new else "")
        if name == "withPermit":
            # The label stays, so only a plain number is certain to be the old form.
            if not NUMBER.match(value):
                if "Duration" not in value and re.search(r"(?i)\w(ms|millis\w*)\b", value):
                    self.changed[at] = 1 if self.value(m.end(), end) else 0
                elif "Duration" not in value:
                    self.note(at, "make sure that this is a `Duration`")
                return
            self.changed[at] = 1 if self.value(m.end(), end) else 0
            return
        literal = NUMBER.match(value)
        if literal and zero and value.startswith("-"):
            return self.note(at, "a `Duration` cannot be negative")
        if literal and written(value) == "zero" and zero:
            if kind == OPTIONAL:
                self.edit(label[0], end, f"{new}: nil")
                self.changed[at] = 0
            else:
                self.note(at, f"{zero}. Leave out this argument")
            return
        self.edit(*label, f"{new}: " if new else "")
        used_duration = self.value(m.end(), end, optional=kind == OPTIONAL)
        if used_duration:
            self.touch(at)
        elif at not in self.changed:
            self.changed[at] = 0
        if zero and not literal:
            self.note(at, f"{zero}. Can the value be 0 here")

    def type_at(self, at):
        return "time.Duration"

    def result(self):
        out, last = [], 0
        for start, end, new in sorted(self.edits, key=lambda e: (e[0], e[1])):
            if start < last:
                raise SystemExit(f"{self.path}: overlapping edits at {start}")
            out += [self.text[last:start], new]
            last = end
        return "".join(out) + self.text[last:]


IMPORT = re.compile(r"(?m)^(?P<lead>[ \t]*(?:///?[ ]?|# )?)(?P<test>@Test )?import (?P<name>[\w./]+)[^\n\\]*$")
SHADOW = re.compile(r"\b(?:let|var)\s+time\b|\btime\s+in\b|\b(?:let|var)\s*\([^)=]*\btime\b")


def code_only(chunk):
    """Blank out line comments and string literals so SHADOW only sees bindings."""
    return re.sub(r'//[^\n]*|"(?:[^"\\]|\\.)*"', lambda m: " " * len(m[0]), chunk)


def enclosing_function_span(text, at):
    """Return (start, end) of the top-level declaration containing `at`, if any."""
    starts = [m.start() for m in re.finditer(r"(?m)^(?:pub\s+)?(?:static\s+)?func\b", text)]
    i = bisect_right(starts, at) - 1
    if i < 0:
        return None
    start = starts[i]
    end = starts[i + 1] if i + 1 < len(starts) else len(text)
    return (start, end)


def scoped_source(base, scopes, prose=lambda at: False):
    """A source that writes `Duration` where a program has a value called `time`."""
    class Scoped(Source):
        def in_prose(self, at):
            return prose(at)

        def type_at(self, at):
            for start, end in scopes:
                if start <= at < end:
                    # For a whole-file scope, inspect the enclosing function if present.
                    if start == 0 and end == len(self.text):
                        span = enclosing_function_span(self.text, at)
                        if span is not None:
                            start, end = span
                    chunk = code_only(self.text[start:end])
                    return "Duration" if SHADOW.search(chunk) else "time.Duration"
            return "time.Duration"
    return Scoped(*base)


def add_import(source, start, end, test, fallback):
    """Insert `import time` into the program between `start` and `end`."""
    # An escaped string has `\n` in place of line ends.
    chunk = source.text[start:end]
    found = [m for m in IMPORT.finditer(chunk)]
    if any(m["name"] == "time" and (test or not m["test"]) for m in found):
        return True
    if found:
        after = [m for m in found if m["name"] < "time"]
        pick = after[-1] if after else found[0]
        line = f"{pick['lead']}{'@Test ' if test else ''}import time"
        if after:
            source.edit(start + pick.end(), start + pick.end(), "\n" + line)
        else:
            source.edit(start + pick.start(), start + pick.start(), line + "\n")
        return True
    flat = re.search(r"import tasks\\n", chunk)
    if flat:
        if "import time\\n" not in chunk:
            source.edit(start + flat.end(), start + flat.end(), "import time\\n")
        return True
    return fallback()


def declarations(text):
    """The (name, label) pairs and names that a program declares itself."""
    found = set()
    for m in re.finditer(r"\bfunc\s+(\w+)\s*(?:<[^>(]*>)?\(", text):
        try:
            args, _ = arguments(text, m.end())
        except ValueError:
            continue
        found.add(m[1])
        for start, end in args:
            label = re.match(r"\s*(\w+)\s*(?:\w+)?:", text[start:end])
            if label and re.search(r":\s*Int\b", text[start:end]):
                found.add((m[1], label[1]))
    for m in re.finditer(r"\b(?:struct|class)\s+(\w+)[^{]*\{([^}]*)\}", text):
        for field in re.findall(r"\blet (\w+): Int\b", m[2]):
            found |= {(m[1], field), ("", field)}
    return found - {n for n in found if isinstance(n, str) and n not in {*METHODS, *READERS, "durationMs", "remainingMilliseconds", "asMilliseconds"}}


def test_functions(text):
    """The (start, end) of each `@Test` function."""
    found = []
    for m in re.finditer(r"(?m)^@Test\b(?!\s+import)[^\n]*(?:\n@\w[^\n]*)*\s*func [^{]*\{", text):
        end = re.compile(r"(?m)^\}").search(text, m.end())
        line = text[m.start():text.find("\n", m.end()) if "\n" in text[m.end():] else len(text)]
        if line.rstrip().endswith("}") and line.count("{") == line.count("}"):
            found.append((m.start(), m.start() + len(line)))
        elif end:
            found.append((m.start(), end.end()))
    return found


def fences(text, lead):
    """The fenced Finch programs of a text whose lines start with `lead`."""
    pattern = rf"(?m)^{lead}```finch[^\n]*\n(.*?)^{lead}```[ \t]*$"
    return [(m.start(1), m.end(1)) for m in re.finditer(pattern, text, re.S)]


def in_module(path):
    """Whether the files of this folder are one module, and not programs of their own."""
    parents = list(path.resolve().parents)[:4]
    return any((p / "finch.toml").is_file() for p in parents)


def finch(path, text, declared):
    examples = fences(text, r"[ \t]*///? ?")
    def prose(at):
        line = text[text.rfind("\n", 0, at) + 1:at]
        return "//" in line and not any(start <= at < end for start, end in examples)
    source = scoped_source((path, text, declared), [*examples, (0, len(text))], prose)
    source.scan()
    code = []
    for at in source.changed:
        line = text[text.rfind("\n", 0, at) + 1:at]
        inside = [f for f in examples if f[0] <= at < f[1]]
        if inside and source.changed[at]:
            start, end = inside[0]
            source.wanted = getattr(source, "wanted", set()) | {(start, end)}
        elif not inside and "//" not in line and source.changed[at]:
            code.append(at)
    for start, end in sorted(getattr(source, "wanted", ())):
        lead = re.match(r"[ \t]*///? ?", text[start:end])[0]
        def first(start=start, lead=lead):
            source.edit(start, start, f"{lead}import time\n")
            return True
        add_import(source, start, end, False, first)
    if code:
        # Only a test function can use a test-only import. Helpers need a plain one.
        tests = test_functions(text)
        in_tests = all(any(start <= at < end for start, end in tests) for at in code)
        own = [m for m in IMPORT.finditer(text) if not m["lead"]]
        # A plain import in a test file serves its helpers, which need this one too.
        has_plain = any(not m["test"] for m in own)
        test = in_tests and not (path.stem.endswith(("_tests", "_test")) and has_plain)
        # Files of one module share their imports (ignore test files).
        siblings = [
            p.read_text()
            for p in path.parent.glob("*.finch")
            if p != path and not p.stem.endswith(("_tests", "_test"))
        ] if in_module(path) else []
        shared = any(re.search(r"(?m)^import time$", s) for s in siblings)
        head = re.compile(r"(?:[ \t]*//[^\n]*\n|[ \t]*\n)*").match(text).end()
        # A documentation comment belongs to the declaration after it.
        doc = re.search(r"(?m)^///", text[:head])
        head = doc.start() if doc else head
        def top():
            source.edit(head, head, f"{'@Test ' if test else ''}import time\n\n")
            return True
        if not shared or (own and not test and not all(m["test"] for m in own) and any(m["name"] == "tasks" for m in own)):
            body = Imports(own)
            if not any(m["name"] == "time" and (test or not m["test"]) for m in own):
                body.insert(source, test, top)
    return source


class Imports:
    """The imports of a file, without those in its comments."""

    def __init__(self, found):
        self.found = found

    def insert(self, source, test, top):
        if not self.found:
            return top()
        for m in self.found:
            if m["name"] == "time" and m["test"]:  # Not enough for ordinary code.
                return source.edit(m.start("test"), m.end("test"), "")
        after = [m for m in self.found if m["name"] < "time"]
        line = f"{'@Test ' if test else ''}import time"
        if after:
            source.edit(after[-1].end(), after[-1].end(), "\n" + line)
        else:
            source.edit(self.found[0].start(), self.found[0].start(), line + "\n")


def markdown(path, text, declared):
    examples = fences(text, r"[ \t]*")
    source = scoped_source((path, text, declared), examples, lambda at: not any(s <= at < e for s, e in examples))
    source.scan()
    for start, end in examples:
        if any(start <= at < end and source.changed[at] for at in source.changed):
            info = text[text.rfind("```finch", 0, start):start]
            if "ignore" in info and not IMPORT.search(text, start, end):
                continue
            lead = re.match(r"[ \t]*", text[start:end])[0]
            def first(start=start, lead=lead):
                source.edit(start, start, f"{lead}import time\n\n")
                return True
            add_import(source, start, end, False, first)
    return source


RUST = re.compile(r'//[^\n]*|/\*.*?\*/|b?r(#*)"(.*?)"\1|"((?:[^"\\]|\\.)*)"|\'(?:[^\'\\]|\\.[^\']*)\'', re.S)


def rust(path, text, declared):
    strings = [m.span(2) if m[2] is not None else m.span(3) for m in RUST.finditer(text) if m[2] is not None or m[3] is not None]
    source = scoped_source((path, text, declared), strings)
    starts = [s for s, _ in strings]
    def inside(at):
        i = bisect_right(starts, at) - 1
        return i >= 0 and at < strings[i][1]
    source.scan(inside)
    for start, end in strings:
        sites = [at for at in source.changed if start <= at < end and source.changed[at]]
        if sites:
            def missing(at=sites[0]):
                source.note(at, "add `import time` to this program")
                return True
            if "\\n" in text[start:end] and "\n" not in text[start:end] and "import time\\n" not in text[start:end]:
                flat = [m for m in re.finditer(r"(@Test )?import (\w+)\\n", text[start:end])]
                if flat:
                    source.edit(start + flat[-1].end(), start + flat[-1].end(), "import time\\n")
                    continue
            add_import(source, start, end, False, missing)
    return source


KINDS = {".finch": finch, ".md": markdown, ".rs": rust}


def files(paths):
    for path in paths:
        if path.is_file():
            yield path
            continue
        for folder, names, found in os.walk(path):
            names[:] = sorted(n for n in names if n not in SKIPPED)
            yield from (Path(folder, n) for n in sorted(found) if Path(n).suffix in KINDS and n not in KEPT)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--check", action="store_true", help="only print what would change")
    parser.add_argument("paths", nargs="+", type=Path)
    options = parser.parse_args()
    found = [p for p in dict.fromkeys(files(options.paths)) if not p.is_symlink()]
    texts = {p: p.read_text(encoding="utf-8") for p in found}
    module_declared = {}
    for p, t in texts.items():
        if p.suffix == ".finch" and in_module(p):
            module_declared.setdefault(p.parent, set()).update(declarations(t))
    # Production files first, so that the tests of a module see its imports.
    order = sorted(found, key=lambda p: (p.stem.endswith(("_tests", "_test")), str(p)))
    count = calls = 0
    for path in order:
        if path.suffix == ".finch":
            own = module_declared[path.parent] if in_module(path) else declarations(texts[path])
        elif path.suffix == ".rs":
            own = declarations(texts[path])
        else:
            own = set()
        source = KINDS[path.suffix](path, texts[path], own)
        new = source.result()
        if new != texts[path]:
            count += 1
            calls += len(source.changed)
            print(f"changed {path}")
            if not options.check:
                path.write_text(new, encoding="utf-8")
        for line, reason in sorted(set(source.notes)):
            print(f"{path}:{line}: {reason}")
    print(f"{calls} calls in {count} files {'would change' if options.check else 'changed'}", file=sys.stderr)


if __name__ == "__main__":
    main()
