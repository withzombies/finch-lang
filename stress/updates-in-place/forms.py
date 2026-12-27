# The same random program three times: with native collections, with small types
# written here, and with `OrderedDict` and `Deque` of the library. All must print
# the same, whatever the right side of an assignment does. The native collections
# are the expected output. Every other program is compiled for release.
#
# `hush`, `peek` and `spoil` do not print. So the first can run while a field of
# an object is empty, and the others look at that field or change it.
#
#   python3 forms.py FINCHC RUNTIME FIRST COUNT [WORKERS [BASE]]
#
# With BASE, a folder with an older `finchc` and its runtime, the native
# collections of that compiler are the expected output.
import random, re, subprocess, sys, tempfile, os
from concurrent.futures import ThreadPoolExecutor

TYPES = '''struct Table<K: Hashable, V> { let order: [K] = []; let map: [K: V] = [:]; var count: Int { self.map.count } }
impl<K: Hashable, V> Keyed for Table<K, V> {
    func get(_ key: K) -> V? { self.map[key] }
    func updating(_ key: K, _ change: (V?) -> V) -> Table<K, V> {
        let order = if self.map.containsKey(key) { self.order } else { self.order.appending(key) }
        var map = self.map
        map[key] = change(map[key])
        return self.copy(order: order, map: map)
    }
    func removing(_ key: K) -> Table<K, V> { self.copy(order: self.order.filter { k in k != key }, map: self.map.removing(key)) }
}
impl<K: Hashable, V> KeyedLiteral for Table<K, V> {
    static func from(entries: [(K, V)]) -> Table<K, V> {
        var all = Table<K, V>()
        for (key, value) in entries { all[key] = value }
        return all
    }
}
class RowCursor<T> { let items: [T]; var at: Int = 0 }
impl<T> Cursor for RowCursor<T> { func next() -> T? { self.at += 1; return self.items.get(self.at - 1) } }
struct Row<T> { let items: [T] = [] }
impl<T> Sequence for Row<T> { func iter() -> RowCursor<T> { RowCursor(items: self.items) } }
impl<T> Container for Row<T> { var count: Int { self.items.count } }
impl<T> Indexed for Row<T> {
    func item(at index: Int) -> T { self.items[index] }
    func updating(at index: Int, _ change: (T) -> T) -> Row<T> {
        var items = self.items
        items[index] = change(items[index])
        return self.copy(items: items)
    }
}
impl<T> ListLiteral for Row<T> { static func from(items: [T]) -> Row<T> { Row(items: items) } }
'''
HEAD = '''import sync
let ended = sync.Atomic<Int>(0)
class Item { let n: Int }
impl Drop for Item { func drop() { ended.add(1) } }
struct Pack { var m: MAP<Int, [Int]>; var l: LIST<[Int]>; var i: Int }
class Obj { var m: MAP<Int, [Int]>; var l: LIST<[Int]>; var i: Int = 0 }
func say(_ k: Int, _ n: Int) -> Int { print(f"  say {k} {n}"); return n }
func dup(_ xs: [Int]) -> [Int] { print(f"  dup {xs.count}"); return xs + [xs.count] }
func hush(_ xs: [Int]) -> [Int] { var all = xs; for i in 0..<2 { all = all.appending(i + xs.count) }; return all }
func peek(_ o: Obj, _ xs: [Int]) -> [Int] { let more = o.m.count + o.l[0].count + (o.m[0] ?? []).count; return xs + [more] }
func spoil(_ o: Obj, _ xs: [Int]) -> [Int] { o.m[xs.count % 3] = xs; o.l[1] = [o.i]; return hush(xs) }
func each(_ xs: [Int], _ change: (Int) -> Int) -> [Int] { var all = xs; for i in 0..<all.count { all[i] = change(all[i]) }; return all }
func opt(_ xs: [Int]?) -> [Int] { print("  opt"); return xs ?? [7] }
func sure(_ k: Int, _ xs: [Int]) -> Result<[Int], String> { if k % 4 == 3 { .err(f"stop {xs.count}") } else { .ok(xs) } }
func poke(_ o: Obj, _ k: Int) -> Int { o.m[k % 3] = [k, o.i]; o.l[0] = o.l[0] + [k]; o.i += 1; print(f"  poke {k}"); return k }
func ls(_ xs: [Int]) -> String { f"{xs.count}:{xs.reduce(0) { a, b in (a &* 31 &+ b) % 9973 }}" }
func ms(_ m: MAP<Int, [Int]>) -> String {
    var out = ""
    for k in 0..<4 { out = out + (if let xs = m[k] { ls(xs) } else { "-" }) + " " }
    return f"{out}#{m.count}"
}
func show(_ m: MAP<Int, [Int]>, _ cm: MAP<Int, [Int]>, _ l: LIST<[Int]>, _ ns: LIST<Int>, _ g: LIST<LIST<Int>>, _ lg: LIST<LIST<[Int]>>, _ nl: [LIST<[Int]>], _ s: MAP<Int, String>, _ it: MAP<Int, [Item]>, _ b: Pack, _ b2: Pack, _ lp: LIST<Pack>, _ kept: MAP<Int, [Int]>, _ p: (MAP<Int, [Int]>, Int), _ o: Obj, _ c: Obj, _ keep: Obj, _ x: Int) -> String {
    f"{ms(m)}|{ms(cm)}|{rs(l)}|{ns[0]} {ns[1]}|{g[0][0]} {g[0][1]} {g[1][0]} {g[1][1]}|{rs(lg[0])} {rs(lg[1])}|{rs(nl[0])} {rs(nl[1])}|{s[0]!r} {s[1]!r} {s[2]!r}|{it.count} {(it[0] ?? []).count}|{ms(b.m)} {rs(b.l)} {b.i}|{ms(b2.m)} {rs(b2.l)}|{ms(lp[0].m)} {rs(lp[0].l)} {lp[0].i} {rs(lp[1].l)} {lp[1].i}|{ms(kept)}|{ms(p.0)} {p.1}|{ms(o.m)} {rs(o.l)} {o.i}|{ms(c.m)} {rs(c.l)}|{ms(keep.m)}|{x}"
}
func rs(_ l: LIST<[Int]>) -> String { f"{ls(l[0])} {ls(l[1])} {l.count}" }
'''
NAMES = 'm cm l ns g lg nl s it b b2 lp kept p o c keep x'.split()
SHOW = f"show({', '.join(NAMES)})"
TARGETS = {  # type of the value, and how a missing one is filled in
    'm[{k}]': 'lists?', 'b.m[{k}]': 'lists?', 'o.m[{k}]': 'lists?', 'c.m[{k}]': 'lists?', 'cm[{k}]': 'lists?',
    'p.0[{k}]': 'lists?', 'l[{i}]': 'lists', 'b.l[{i}]': 'lists', 'o.l[{i}]': 'lists', 'lg[{i}][{i}]': 'lists',
    'nl[{i}][{i}]': 'lists', 'lp[{i}].l[{i}]': 'lists', 'lp[{i}].m[{k}]': 'lists?', 'lo[{i}].l[{i}]': 'lists',
    'ns[{i}]': 'int', 'lp[{i}].i': 'int', 'g[{i}][{i}]': 'int', 'b.i': 'int', 's[{k}]': 'text?', 'it[{k}]': 'items?',
}


class Program:
    def __init__(self, seed):
        self.r = random.Random(seed)

    def pick(self, *options):
        return self.r.choice(options)

    def key(self):
        r = self.r.random()
        if r < .5: return str(self.r.randrange(3))
        if r < .7: return self.pick('a', 'k', 'a % 2')
        if r < .8: return f'ns[{self.r.randrange(2)}] % 3'
        return self.pick(f'say(k, {self.r.randrange(3)})', 'poke(o, a)', 'bump()')

    def index(self):
        r = self.r.random()
        if r < .6: return str(self.r.randrange(2))
        if r < .8: return self.pick('a % 2', 'k % 2')
        return self.pick(f'say(k, {self.r.randrange(2)})', 'poke(o, a) % 2', 'bump() % 2')

    def place(self):
        shape = self.pick(*TARGETS)
        kind = TARGETS[shape]
        while '{' in shape:
            shape = re.sub(r'\{k\}', lambda _: self.key(), shape, count=1)
            shape = re.sub(r'\{i\}', lambda _: self.index(), shape, count=1)
        return shape, kind

    def read(self, kind):
        """A place that has the wanted type, or a plain value."""
        for _ in range(12):
            shape, found = self.place()
            if found.rstrip('?') == kind:
                return self.full(shape, found)
        return {'lists': '[a]', 'int': 'k', 'text': '"q"', 'items': '[Item(n: k)]'}[kind]

    def full(self, shape, kind):
        if not kind.endswith('?'):
            return shape
        empty = {'lists?': '[]', 'text?': '""', 'items?': '[]'}[kind]
        if shape.endswith(']') and self.r.random() < .3:
            depth = 0
            for at in range(len(shape) - 1, -1, -1):
                depth += {']': 1, '[': -1}.get(shape[at], 0)
                if depth == 0: break
            default = empty if kind != 'lists?' else self.pick('[]', '[a]', '[say(9, k)]')
            return f'{shape[:at]}.get({shape[at + 1:-1]}, default: {default})'
        return f'({shape} ?? {empty})'

    def int(self, old, depth):
        choice = self.r.randrange(10)
        if old and self.r.random() < .5: return old
        if choice < 3 or depth > 2: return self.pick('a', 'k', '1', '5')
        if choice == 3: return f'say(a, {self.int(old, depth + 1)})'
        if choice == 4: return f'({self.int(old, depth + 1)} &+ {self.int(old, depth + 1)}) % 97'
        if choice == 5: return self.pick('m.count', 'l.count', 'b.m.count', 'cm.count', 'l[0].count', 'o.m.count')
        if choice == 6: return self.pick('poke(o, a)', 'bump()')
        if choice == 7: return f'(if {self.int(old, depth + 1)} > 3 {{ {self.int(old, depth + 1)} }} else {{ say(k, 2) }})'
        if choice == 8: return self.pick('ns[0]', 'g[0][1]', 'p.1', 'b.i', 'o.i', 'lp[1].i')
        return f'sure(k, [{self.int(old, depth + 1)}])?.count'.replace('sure', '(sure', 1).replace('?.', '?).', 1)

    def lists(self, old, raw, depth):
        if old and self.r.random() < .55: return old
        again = lambda: self.lists(old, raw, depth + 1)
        number = lambda: self.int(None, depth + 1)
        choice = self.r.randrange(13 if depth < 3 else 3)
        if choice < 2: return f'[{number()}]'
        if choice == 2: return self.read('lists')
        if choice in (3, 4): return f'({again()} + {again()})'
        if choice in (5, 6): return f'{again()}.appending({number()})'
        if choice == 7:
            call = self.pick('dup(', 'hush(', 'hush(', f'peek({self.pick("o", "c")}, ', f'spoil({self.pick("o", "c")}, ')
            if self.r.random() < .3:
                change = self.pick('v + 1', 'v + a', 'v + o.i', 'v + o.m.count', 'v + o.l[0].count', 'bump() + v')
                return f'each({again()}) {{ v in {change} }}'
            return f'{call}{again()})'
        if choice == 8: return f'(sure(k, {again()})?)'
        if choice == 9: return f'(if {number()} % 2 == 0 {{ {again()} }} else {{ {again()} }})'
        if choice == 10: return f'{again()}.map {{ v in v + a }}'
        if choice == 11 and raw: return f'opt({raw})'
        if choice == 12 and raw: return f'(if let found = {raw} {{ found.appending({number()}) }} else {{ [{number()}] }})'
        return f'{{ (xs: [Int]) -> [Int] in xs + [k] }}({again()})' if 0 else again()

    def value(self, shape, kind):
        old = self.full(shape, kind) if self.r.random() < .85 else None
        raw = shape if old and kind.endswith('?') else None
        base = kind.rstrip('?')
        if base == 'lists': return self.lists(old, raw, 0)
        if base == 'int': return self.int(old, 0)
        if base == 'text':
            old = old or '"z"'
            return self.pick(f'{old} + "x"', f'f"{{{self.int(None, 1)}}}" + {old}', f'({old} + f"{{{self.int(None, 1)}}}")', '"n"').replace('f"{"', 'f"{"')
        return f'{old or self.read("items")} + [Item(n: {self.int(None, 1)})]'

    def statement(self):
        r = self.r.random()
        if r < .08: return self.pick('kept = m', 'b2 = b', 'g = [g[1], g[0]]', 'lp = [b, lp[0]]', 'keep.m = o.m')
        shape, kind = self.place()
        if r < .16 and not kind.endswith('?'):
            return f'({shape}, x) = ({self.value(shape, kind)}, say(1, k))'
        if r < .32 and kind == 'int': return f'{shape} {self.pick("+=", "-=")} {self.int(None, 1)}'
        if r < .32 and kind == 'lists': return f'{shape} += {self.lists(None, None, 1)}'
        if r < .4: return f'if k % 2 == {self.r.randrange(2)} {{ {shape} = {self.value(shape, kind)} }}'
        if r < .46: return f'for a in 0..<{self.r.randrange(1, 3)} {{ {shape} = {self.value(shape, kind)} }}'
        return f'{shape} = {self.value(shape, kind)}'

    def function(self, number):
        body = [self.statement() for _ in range(self.r.randrange(4, 9))]
        # A closure that reads the variables keeps them in boxes.
        boxed = self.r.random() < .3
        look = 'show()' if boxed else SHOW
        show = f'    let show = {{ {SHOW} }}\n' if boxed else ''
        lines = '\n'.join(f'    {line}\n    print({look})' for line in body)
        bump = 'cm[bumps % 3] = [bumps]; ' if self.r.random() < .5 else ''
        return f'''func f{number}(_ k: Int) -> Result<Int, String> {{
    let a = k % 3
    var x = 0
    var bumps = 0
    var m: MAP<Int, [Int]> = [0: [1], 1: [k]]
    var cm: MAP<Int, [Int]> = [0: [2]]
    var l: LIST<[Int]> = [[1], [2, 3]]
    var ns: LIST<Int> = [k, 4]
    var g: LIST<LIST<Int>> = [[1, 2], [3, 4]]
    var lg: LIST<LIST<[Int]>> = [[[1], []], [[2], [3]]]
    var nl: [LIST<[Int]>] = [[[1], []], [[2], [3]]]
    var s: MAP<Int, String> = [1: "one"]
    var it: MAP<Int, [Item]> = [0: [Item(n: 1)]]
    var b = Pack(m: [0: [5]], l: [[6], []], i: 1)
    var b2 = b
    var lp: LIST<Pack> = [b, b]
    var kept = m
    var p: (MAP<Int, [Int]>, Int) = ([1: [8]], 2)
    let o = Obj(m: [0: [9]], l: [[1], [2]])
    let c = Obj(m: [2: [9]], l: [[1], [2]])
    let keep = Obj(m: [:], l: [[], []])
    let lo: LIST<Obj> = [o, c]
    let bump = {{ bumps += 1; {bump}print(f"  bump {{bumps}}"); bumps % 3 }}
{show}{lines}
    return .ok(x)
}}
'''

    def text(self):
        count = 6
        functions = ''.join(self.function(i) for i in range(count))
        calls = '\n'.join(f'    for k in 0..<5 {{ print(f"f{i} {{k}}"); print(f"{{f{i}(k)!r}}") }}' for i in range(count))
        return HEAD + functions + f'func main() {{\n{calls}\n    print(ended.add(0))\n}}\n'


def split_type(text, at):
    """The end of the type arguments that start at `at`, and the first comma."""
    depth, end, comma = 1, at, None
    while depth:
        c = text[end]
        if c == '<': depth += 1
        elif c == '>' and text[end - 1] != '-': depth -= 1
        elif c == ',' and depth == 1 and comma is None: comma = end
        end += 1
    return end, comma


def native(text):
    while found := re.search(r'(LIST|MAP)<', text):
        end, comma = split_type(text, found.end())
        inner = text[found.end():end - 1]
        if found[1] == 'MAP':
            inner = text[found.end():comma] + ': ' + text[comma + 1:end - 1].strip()
        text = f'{text[:found.start()]}[{inner}]{text[end:]}'
    return 'import collections\n' + text


def library(text):
    return 'import collections\n' + TYPES + text.replace('MAP<', 'Table<').replace('LIST<', 'Row<')


def standard(text):
    return 'import collections\n' + text.replace('MAP<', 'collections.OrderedDict<').replace('LIST<', 'collections.Deque<')


def output(folder, name, text, compiler, runtime, profile):
    path = os.path.join(folder, name + '.finch')
    with open(path, 'w') as file: file.write(text)
    done = subprocess.run([compiler, 'run', path, '--no-cache', '--runtime-lib', runtime, *profile], capture_output=True, text=True, timeout=300)
    return done.returncode, done.stdout, done.stderr


def check(seed, compiler, runtime, base):
    text = Program(seed).text()
    profile = ['--release'] if seed % 2 else []
    with tempfile.TemporaryDirectory() as folder:
        first = (os.path.join(base, 'finchc'), os.path.join(base, 'libfinch_rt.a')) if base else (compiler, runtime)
        want = output(folder, 'expected', native(text), *first, profile)
        if want[0] != 0: return seed, 'skipped', want[2][:600]
        for types in (native, library, standard) if base else (library, standard):
            got = output(folder, types.__name__, types(text), compiler, runtime, profile)
            if got[0] != 0: return seed, 'failed', f'{types.__name__}: {got[2][:900]}'
            if want[1] != got[1]: break
        else:
            return seed, 'same', ''
    pairs = zip(want[1].splitlines(), got[1].splitlines())
    at = next((i for i, (a, b) in enumerate(pairs) if a != b), 0)
    lines = want[1].splitlines()
    return seed, 'different', '\n'.join(lines[max(0, at - 4):at + 1] + [f'-- {types.__name__}'] + got[1].splitlines()[at:at + 1])


if __name__ == '__main__':
    compiler, runtime, first, count = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
    workers = int(sys.argv[5]) if len(sys.argv) > 5 else 4
    base = sys.argv[6] if len(sys.argv) > 6 else None
    totals = {}
    with ThreadPoolExecutor(workers) as pool:
        for seed, state, detail in pool.map(lambda s: check(s, compiler, runtime, base), range(first, first + count)):
            totals[state] = totals.get(state, 0) + 1
            if state != 'same' and totals[state] <= 5: print(f'seed {seed}: {state}\n{detail}\n')
    print(totals)
    sys.exit(bool(totals.get('failed') or totals.get('different')))
