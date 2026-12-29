# UTF-8 Strings and Copy-on-Write Collections

Strings, arrays, dictionaries, and sets in Finch are all **value types** backed by copy-on-write (CoW) storage. Assigning or passing a collection is O(1); the underlying buffer is only copied if you update a collection that is shared with another binding.

## UTF-8 strings

Every Finch `String` is guaranteed to hold valid UTF-8 bytes.

### Literals, f-strings and raw strings

```finch
let name = "Finch"
let greeting = f"Hello, {name}! 2 + 2 = {2 + 2}"

// Raw strings keep backslashes. There is no raw f-string, so escape them there
let regex = #"^\d{4}-\d{2}-\d{2}$"#
let folder = f"path={name}\\data"

// Multiline strings strip common leading indentation matching the closing `"""`
let banner = """
    Line 1
    Line 2
    """
```

### Formatting with f-strings

For a first example with the terminal output alongside the program,
start with [`print` and f-strings](printing-and-formatting.md).

Place `f` immediately before a single-line or multiline string to put
Finch expressions in braces. Double a literal brace as `{{` or `}}`. You
can still use escapes such as `\n` and `\u{301}`. A field can contain a
call, subscript, closure or another string. `\(value)` is an error.

```finch
let name = "fetch"
let total = 1234567
let cost = 1234.5
let rate = 0.875
let row = f"|{name:<10}|{total:,d}|{cost:>12,.2f}|{rate:.1%}|"
assert(row == "|fetch     |1,234,567|    1,234.50|87.5%|")
assert(f"{{{42:#06x}}}" == "{0x002a}")
```

A colon introduces formatting options. A width is a **minimum**.
Text aligns left by default and numbers align right. Use `<`, `>` or
`^` to choose left, right or center alignment. A single grapheme
before the alignment sets the fill. Centering puts an extra position
on the right. Text precision clips before padding. Both width and
precision count grapheme clusters.

```finch
let title = "e\u{301}🐦!"
assert(f"{title:.^5.2s}" == ".e\u{301}🐦..")
let width = 8
let digits = 2
assert(f"{12.5:{width}.{digits}f}" == "   12.50")
```

| Format | Meaning |
| --- | --- |
| `d`, `b`, `o`, `x`, `X` | Decimal, binary, octal or hexadecimal integer digits. Add `#` for a nondecimal prefix. Negative values keep a leading minus sign. |
| `+`, `-`, space | Always show a sign, show negative signs only, or reserve a space for positive numbers. |
| `=`, `0` | Align padding after the sign and prefix. A leading zero on the width requests this alignment with zero fill. |
| `,`, `_` | Group decimal digits in threes. For other bases, `_` groups digits in fours. |
| `f`, `e`, `%` | Fixed decimal, scientific notation or a ratio multiplied by 100 with a percent sign. Precision counts fractional digits. |
| `g` | Choose fixed or scientific notation based on the rounded exponent. Precision counts significant digits. |

Floating-point codes default to six digits of precision. Use `F`, `E`
or `G` for uppercase output. Rounding uses the stored binary value
and breaks exact ties toward the even digit. For example,
`f"{0.125:.2f}"` produces `"0.12"`. Without a code, a number uses
ordinary display text. A floating-point precision requires a code.

Use `!r` to request [`Debug`](stdlib/prelude.md#debug) and `!s` to
convert through [`Display`](stdlib/prelude.md#display) before applying
text formatting. Ordinary fields require `Display`. Booleans print
`true` or `false`, and `!s` lets you align that text. A trailing `=`
copies the expression and its spacing into the output. It defaults
to `Debug` unless you supply a conversion or a format.

```finch
let n = 42
let path = "old\tdata"
assert(f"{n + 1=}" == "n + 1=43")
assert(f"{n=:#06x}" == "n=0x002a")
assert(f"{path=}" == "path=\"old\\tdata\"")
```

Fields run left to right. Each field evaluates the value once, then
the width, then the precision, before converting the value. Use
nonnegative `Int` expressions for dynamic dimensions. The compiler
rejects negative constants. A computed negative dimension fails a
precondition. Propagating an error with `?` discards the partial
string and skips later fields.

**Reject** an integer field with a precision. To pad an integer to
two digits, use `f"{n:02d}"`.

```finch,compile_fail
let n = 7
print(f"{n:.2d}")
```

### Exact byte equality and explicit normalization

Finch compares and hashes strings by **exact UTF-8 bytes**. That keeps `==` and dictionary lookups fast and predictable across platforms:

```finch
let composed = "\u{E9}"      // U+00E9 ("é")
let decomposed = "e\u{301}"  // "e" + U+0301 combining acute accent

assert(composed != decomposed)
assert(composed.normalized(.nfc) == decomposed.normalized(.nfc))
```

When comparing user-entered text where canonical Unicode equivalence matters, normalize explicitly with `.normalized(.nfc)`.

### Grapheme clusters, scalars, and UTF-8 bytes

Choose the unit that matches the operation.

- **Extended grapheme clusters (default):** `for ch in text` yields each user-perceived character as a `String`. `text.count`, `text.prefix(_:)`, `text.suffix(_:)`, `text.dropFirst(_:)`, and `text.dropLast(_:)` all count extended grapheme clusters.
- **Unicode scalars:** `text.scalars` (e.g. `text.scalars.count`).
- **UTF-8 bytes** use `text.utf8`.
- **UTF-16 and UTF-32 code units** use `text.utf16` and `text.utf32`. See [Converting text and bytes](stdlib/strings.md#converting-text-and-bytes) for typed arrays and wire formats.

```finch
let text = "e\u{301}👩🏽‍💻"

print(f"clusters={text.count}")         // 2
print(f"scalars={text.scalars.count}")  // 6
print(f"bytes={text.utf8.count}")       // 18
# precondition(text.count == 2 && text.scalars.count == 6 && text.utf8.count == 18)

for ch in text {
    print(ch) // prints "é" then "👩🏽‍💻"
}
```

The decomposed `é` occupies three bytes. The woman, skin tone modifier,
zero-width joiner and laptop occupy 4 + 4 + 3 + 4 more. The two clusters
use six scalars and eighteen bytes.

### No integer indexing — use checked `slice(utf8:)`

Integer indexing (`text[0]`) is **rejected at compile time** because indexing into UTF-8 by integer offset is either slow (O(n) for graphemes) or unsafe (splitting multi-byte sequences).

Instead, locate byte boundaries with `byteOffset(of:)` and extract substrings safely with `slice(utf8:)`, which returns `String?` (`nil` if a bound falls out of range or inside a UTF-8 code point):

```finch
let word = "e\u{301}" // 3 UTF-8 bytes: 'e' (1 byte) + U+0301 (2 bytes)

let ok = word.slice(utf8: 0..<1)      // .some("e")
let bad = word.slice(utf8: 0..<2)     // nil (splits combining accent!)

let line = "key=value"
if let eq = line.byteOffset(of: "=") {
    let key = line.slice(utf8: 0..<eq) ?? ""
    print(key) // "key"
}
```

Common `String` methods include `isEmpty`, `hasPrefix(_:)`, `hasSuffix(_:)`, `contains(_:)`, `trimmed()`, `lowercased()`, `uppercased()`, `replacing(_:with:)`, `split(separator:)`, `lines()`, and `repeating(_:)`.

## Arrays (`Array<T>` / `[T]`)

Arrays preserve element index order and support `[T]` shorthand syntax:

```finch
let nums = [5, 1, 4, 2, 3]
let first = nums[0]          // 5
let length = nums.count      // 5
```

Because `Array` is a value type with immutable receivers, structural updates return a new array (sharing or reusing the buffer via copy-on-write):

```finch
var tags = ["api", "v1"]
let snapshot = tags                 // O(1) value copy
tags = tags.appending("stable")     // `snapshot` still has ["api", "v1"]

assert(snapshot.count == 2)
assert(tags.count == 3)
```

### Updating a collection in place

Assigning the result back to where the value came from, as in
`self.tags = self.tags.appending(tag)`, updates the storage in place if
nothing else holds it. This covers

- `appending`, `replacing(at:with:)`, `inserting`, `removing`,
  `removingFirst()` and `removingLast()` on an array,
- `inserting`, `removing` and `merging` on a dictionary, also with a closure
  for keys in both,
- `inserting`, `removing`, `union`, `subtracting` and `symmetricDifference`
  on a set,
- `+`, `+=` and an f-string that starts with the old string, as in
  `line = f"{line}, {word}"`.

Inserting or removing in the middle of an array still moves the elements
after that position, so prefer the end of a large array. `intersection`
and `filter` build a new collection.

The value can be a variable, a class or actor field, or part of another
value: a struct, a tuple, an optional, an array element or a dictionary entry.
Rebuild the outer value in the same assignment:

```finch
struct Order {
    let id: Int
    let items: [Int]
}

impl Order {
    func adding(_ item: Int) -> Order {
        self.copy(items: self.items.appending(item))
    }
}

var orders = [Order(id: 1, items: [])]
var byDay: [String: [Int]] = [:]
var latest: (Int, [Int]) = (0, [])
var draft: [Int]? = .some([])
for item in 0..<3 {
    // None of these copies the earlier items.
    orders[0] = orders[0].adding(item)
    byDay["mon"] = byDay.get("mon", default: []).appending(item)
    latest = (item, latest.1.appending(item))
    if let items = draft { draft = .some(items.appending(item)) }
}
assert(orders[0].items == [0, 1, 2])
assert(byDay["mon"] == .some([0, 1, 2]))
assert(latest.1 == [0, 1, 2] && draft == .some([0, 1, 2]))
```

Assign the update itself, or put it in a tuple, an initializer, `copy` or an
enum case, as above.

#### Methods of your own types

`x = x.method(...)` hands the value to the method, which can then change the
collections inside in place. Write the method as you like, with variables,
branches, loops, early returns and `?`:

```finch
struct Deck { let cards: [Int]; let dealt: Int = 0 }
impl Deck {
    func dealing() -> Deck {
        if self.cards.isEmpty { return self }
        let cards = self.cards.removingLast()
        return self.copy(cards: cards, dealt: self.dealt + 1)
    }
}
var deck = Deck(cards: [3, 1, 2])
for _ in 0..<5 { deck = deck.dealing() }
assert(deck.cards == [] && deck.dealt == 3)
```

This is a promise. No collection in `x` is copied if

- `x` is a local variable, or an element or entry in one, or a field of an
  object with a [quiet method](#when-a-field-keeps-its-value),
- nothing else holds the collection,
- no function on the way needs its old value after changing it, and
- `x` holds at most 16 collections directly.

An operator of your type is a method too, so `x = x + y`, `x += y` and `x = -x`
keep the promise. So do a chain, as in `x = x.first().second()`, and `map` and
`andThen` of an optional, as in `lists[0] = lists[0].map { list in ... }`.
`x = x + x` needs the old value for its right side and copies it once.

Values with a `drop` method and others whose end a program can see have one
more condition: the method gives them no name of their own. See [what still
copies](#what-still-copies).

The third condition is the one to watch. This method copies on every call,
and `finch lint` reports it as `L0033`:

```finch
struct Hand { let cards: [Int]; let left: Int = 0 }
impl Hand {
    func dealing() -> Hand {
        // finch-lint: allow(L0033)
        let cards = self.cards.removingLast()
        // The line above has to keep the old array for this one.
        return self.copy(cards: cards, left: self.cards.count - 1)
    }
}
assert(Hand(cards: [1, 2]).dealing().left == 1)
```

Read `self.cards.count` into a variable before the change. A variable made
before a branch that returns `self` has the same effect, so make it inside the
branch that changes it. The lint looks at methods that return their own type,
and at loops. A second owner exists only at run time, so check for it with
[`testing.expectInPlace`](testing-formatting-and-editors.md#updates-in-place).

A class instance that the method removes from the value ends in the method,
not after the assignment. Its `drop` method runs there.

#### When a field keeps its value

A field of a class or an actor changes in place in the same way, and so does a
variable that a closure changes:

```finch
struct Poll { let votes: [Int] = [] }
impl Poll {
    func adding(_ vote: Int) -> Poll {
        let votes = self.votes.appending(vote)
        return self.copy(votes: votes)
    }
    func mapping(_ change: (Int) -> Int) -> Poll {
        let votes = self.votes.map(change)
        return self.copy(votes: votes)
    }
}
actor Booth {
    var poll: Poll = Poll()
    var rooms: [String: Poll] = [:]
    var bonus: Int = 0
}
impl Booth {
    func vote(_ n: Int) {
        self.poll = self.poll.adding(n)
        self.rooms["hall"] = (self.rooms["hall"] ?? Poll()).adding(n)
        self.poll = self.poll.mapping { vote in vote + self.bonus }
    }
    func total() -> Int { self.poll.votes.sum() }
}
let booth = Booth()
booth.vote(3)
booth.vote(4)
assert(booth.total() == 7)
```

Others can reach a field, and nobody may find it empty. So the field gives its
value to the method only if everything that runs until the new value is stored
is **quiet**:

- It does not wait, and starts no task. A call of an actor waits. `print` does
  not.
- It calls no method of an `any` value and no foreign function.
- It calls only closures that the compiler can see: written at the call, or in
  a `let` of the same function. A closure that the function got as a
  parameter can do anything.
- It runs no `onExit` action, and no `?` comes between the call and the store,
  as in `self.poll = self.poll.checked(n)?`.
- It does not look at the same field, in any object of the class. This includes
  closures, and the `drop` methods of the values that can end.

What an argument does before the call does not matter, so
`self.poll = self.poll.adding(self.ask())` is fine. A trait method on a type
parameter counts as the method that runs for the actual type.

If something is not quiet, the result is the same, but the change copies the
collection. One line far away can be the reason, so `finch lint` names it:

```finch
actor Counter { var lines: Int = 0 }
impl Counter { func add() { self.lines += 1 } }
struct Log { let lines: [String] = [] }
impl Log {
    func adding(_ line: String, _ counter: Counter) -> Log {
        note(counter)
        let lines = self.lines.appending(line)
        return self.copy(lines: lines)
    }
}
func note(_ counter: Counter) { counter.add() }
actor Journal { var log: Log = Log(); let counter: Counter = Counter() }
impl Journal {
    // finch-lint: allow(L0034)
    func add(_ line: String) { self.log = self.log.adding(line, self.counter) }
}
Journal().add("open")
```

```text
warning[L0034]: this copies the whole collection, because `log` keeps the old value while `adding` runs [field-copied-by-call]
  --> journal.finch:14:32
   |
11 | func note(_ counter: Counter) { counter.add() }
   |                                 ------------- `add` can wait or start a task
...
14 |     func add(_ line: String) { self.log = self.log.adding(line, self.counter) }
   |                                ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ the time grows with the size of the collection
   |
   = note: help: do this before or after the change, outside of `adding`
```

Call `note` in `add` instead, before or after the change.

A cancelled task finishes a quiet call before it stops, so an actor never keeps
an empty field. A long loop in such a method delays the cancellation until the
method returns.

An entry of a [collection of your own](traits-and-generics.md#brackets-and-literals)
changes in place too: `rooms["hall"] = (rooms["hall"] ?? []) + [2]` hands the
list to `updating`. In a field the rule above holds for `updating`.

#### Values under a lock

A value in a `Mutex` is updated in place too, if the closure given to
`withLock` or `sync.withLocks` returns the update.

```finch
let visits: Mutex<[String: Int]> = Mutex([:])
let isNew = visits.withLock { seen in
    if seen.containsKey("/home") { return (seen, false) }
    return (seen.inserting(1, forKey: "/home"), true)
}
assert(isNew && visits.read().count == 1)
```

The tuple can also be the value of a branch of an `if` or `match` that ends the
closure. The reply can read the old value, as in
`{ v in (v.appending(1), v.count) }`, but a reply that is the old collection
needs a copy.

The update can be a call of your own method too, as in
`{ deck in (deck.dealing(), true) }`, if the method is
[quiet](#when-a-field-keeps-its-value). A cancelled task finishes this call
before it stops. These also cost a copy:

- The closure stores the new collection in a local variable before it returns.
- The reply reads the old value after a call of your own method.
- The call passes a closure from a variable outside of the lock. Write the
  closure at the call, or pass a function.
- Your own method changes only a part of the value, as in
  `{ shop in (shop.copy(order: shop.order.adding(1)), true) }`.
- The closure starts a `par let` child in the block that returns the tuple.

#### What still copies

Finch copies the collection if its old value could still be read during the
update. That happens in these cases:

- Another variable or a closure still holds the old value. This includes the
  name that `if let` or `match` gives to it. A built-in update or a function of
  one expression still works there. For other methods use `??`, as in
  `draft = .some((draft ?? start).dealing())`.
- The collection contains instances whose end the program can see, and it is
  part of a named variable. That is an instance with a `drop` method, one that
  a `weak` reference watches, a closure, a trait object or a handle. A name
  keeps these until the end of its scope, unless `x = x.method(...)` replaces
  the whole value. So `if let` and `let next = self.adding(item)` copy at the
  next change. Use `??` with a built-in update, or return the update directly.
- An `if` or `match` expression chooses the new value, and the value contains
  such an instance. The same holds if your own method makes the value for a
  field, element or entry. Use an `if` or `match` statement with an assignment
  in each branch that changes the value.
- Something uses the result of `Mutex.update`, which is the previous value.
  `m.update { v in v.appending(1) }` as a statement updates in place, unless the
  value contains such an instance. Use `withLock`, which updates these in place
  too.
- One assignment updates several fields, as in
  `(shop.items, shop.names) = (…)`. Write one assignment for each.
- The update is an argument of another update, as in
  `map = map.inserting(map.get("a", default: []).appending(1), forKey: "a")`.
  Assign the entry with a subscript, `map["a"] = …`.
- The collection is inside an enum other than an optional, such as a `Result`,
  and a method or `map` changes it.
- The keys of a dictionary or set in a field, element or entry have a
  handwritten `Hashable` or `Equatable`. Keys that request both in their
  header, as in `struct Key: Equatable, Hashable`, avoid the copy.
- `merging` into a field, element, entry or `Mutex` copies a dictionary whose
  values are, or contain, class instances, whatever its keys are. Assign the
  entries with a subscript instead.
- A field of a class or an actor gets its new value from a call that is not
  [quiet](#when-a-field-keeps-its-value).
- `copy` gets a part of a field from your own method, as in
  `self.room = self.room.copy(poll: self.room.poll.adding(1))`. Declare the
  field of the struct with `var` and assign it, `self.room.poll = self.room.poll.adding(1)`.

`finch lint` reports the cases with keys and `merging` in a loop as `L0029` when
the old value is in a field, and a call that is not quiet as `L0034`. It does not
report array elements or dictionary entries as `L0029`.

A change through a variable is the most common way to get a copy by accident:

```finch
actor Rooms { var members: [String: [Int]] = [:] }
impl Rooms {
    func addSlowly(_ room: String, _ id: Int) {
        var known = self.members[room] ?? []
        // The entry still holds the old array.
        // finch-lint: allow(L0030)
        known = known.appending(id)
        self.members[room] = known
    }
    func add(_ room: String, _ id: Int) {
        self.members[room] = (self.members[room] ?? []).appending(id)
    }
    func addAll(_ room: String, _ ids: [Int]) {
        for id in ids {
            if id > 0 { self.add(room, id) }
        }
    }
    func count(_ room: String) -> Int { (self.members[room] ?? []).count }
}
let rooms = Rooms()
rooms.addSlowly("a", 1)
rooms.add("a", 2)
rooms.addAll("a", [3, 0, 4])
assert(rooms.count("a") == 4)
```

`addSlowly` copies the array on every call, and `L0030` reports it. Use one
assignment for each change, as in `add`. Several of them, as in `addAll`, copy
nothing either. Do not store an empty array in the field while you change the
old one. A wait or a `?` in between would lose the array.

### Joining and growing arrays

`+` joins two arrays into a new one, and `+=` adds an array to the end of a
variable, field or element. Neither changes another copy of the array.

```finch
let header: [UInt8] = [0x01, 0x02]
let body: [UInt8] = [0x41, 0x42]
var packet = header + body
packet += [0xff]
precondition(packet == [0x01, 0x02, 0x41, 0x42, 0xff])
precondition(header.count == 2)
```

`items += [item]` costs as much as `items = items.appending(item)`, because
Finch does not build the array on the right. Both grow the storage in place
if nothing else holds it. In a chain of calls, `appending(_:)` and
`appending(contentsOf:)` do the same as `+`.

Each `+` in a loop such as `all = [n] + all` copies everything again. Add at
the end instead. To go through two arrays without building a third, use
[`streams.chain`](stdlib/streams.md).

**Reject** an element without brackets. Both sides must be arrays with the
same type of element, so that `rows += [[1, 2]]` clearly adds one row. Finch
highlights the right side with `E0331`, or `E0356` for `+`, and suggests
`[value]`.

```finch,compile_fail
var items = [1, 2]
items += 3
```

A dictionary entry is optional, so `rooms["a"] += [1]` is an error as well.
Write `rooms["a"] = (rooms["a"] ?? []) + [1]`.

### Updating a nested value

Assign through a `var` to edit a single cell. Finch evaluates the receiver and
each index once, from left to right. A compound assignment reads that cell
before evaluating the right-hand side. It then replaces just that cell, so
changes the right-hand side made to other cells survive.

```finch
func main() {
    var sheet = [[10, 20]]
    let saved = sheet
    let column = Atomic(0)
    sheet[0][column.fetchAdd(1)] += 3
    precondition(column.read() == 1)
    precondition(sheet[0][0] == 13 && sheet[0][1] == 20)
    precondition(saved[0][0] == 10)
}
```

Every enclosing value field must be mutable. A class reference works
differently. A `let` array of class references still lets you edit a `var`
field on one of those objects. The array contains the same references
after the edit.

**Reject** the following edit because each row stores its cells in a
`let` field. Making just the outer array mutable cannot change that field.

```finch,compile_fail
struct Row { let cells: [Int] }
func main() {
    var sheet = [Row(cells: [10, 20])]
    sheet[0].cells[0] += 3
}
```

### Transforming and querying arrays

```finch
let nums = [5, 1, 4, 2, 3]

let doubled = nums.map { n in n * 2 }
let evens = nums.filter { n in n % 2 == 0 }
let big = nums.compactMap { n in
    if n > 2 { return .some(n * 10) }
    return nil
}
let product = nums.reduce(1) { acc, n in acc * n }
let sorted = nums.sorted()
let descending = nums.sorted(by: { a, b in a > b })

let csv = nums.map { n in f"{n}" }.join(", ")

assert(csv == "5, 1, 4, 2, 3")
assert(nums.contains(4))
assert(nums.contains(where: { n in n > 4 }))
assert(nums.allSatisfy { n in n > 0 })
```

All three forms of `sorted` are stable. Equal elements keep their
input order. The default order uses `Comparable`. For a custom order, the
predicate must be true only when its first argument comes strictly before
its second. For example, sorting on priority alone keeps the earlier job
first when two priorities match.

```finch
struct Job {
    let name: String
    let priority: Int
}

func main() {
    let jobs = [
        Job(name: "a", priority: 1),
        Job(name: "b", priority: 2),
        Job(name: "c", priority: 1)
    ]
    let ordered = jobs.sorted(by: { a, b in a.priority > b.priority })
    assert(ordered.map { job in job.name } == ["b", "a", "c"])
    assert(jobs[0].name == "a")
}
```

To sort by one or more properties, give their value as a key. `sorted(byKey:)`
calls the closure once per element. A tuple compares its parts from left to
right:

```finch
struct File {
    let name: String
    let folder: Bool
    let size: Int
}

func main() {
    let files = [
        File(name: "b.txt", folder: false, size: 10),
        File(name: "src", folder: true, size: 0),
        File(name: "a.txt", folder: false, size: 90),
    ]
    let shown = files.sorted(byKey: { file in (!file.folder, file.name) })
    assert(shown.map { file in file.name } == ["src", "a.txt", "b.txt"])
    assert(files.map { file in file.size }.max() == .some(90))
}
```

For the largest first, use `sorted(by:)` as with the jobs above. Do not
reverse the result of `sorted(byKey:)`: that also reverses equal elements.

`Bool`, tuples, optionals and arrays have a default order if their parts do.

| Type | Order |
| --- | --- |
| `Bool` | `false`, then `true` |
| Tuple | The first part that differs decides |
| `T?` | `nil`, then the values |
| `[T]` | The first element that differs decides. If there is none, the shorter array comes first |

The operators `<`, `<=`, `>` and `>=` follow it too, as in `(2, "b") < (2, "c")`.

`min()` and `max()` return the first of the smallest or largest elements, or
`nil` for an empty array. To compare by a key, use `collections.minByKey` or
`collections.maxByKey`.

Sorting takes at most `O(n log n)` comparisons and a single linear scan
when the input is already ordered. The default `Float64` order places
NaNs last, so `max()` is NaN if the array contains one and `min()` is not.
A predicate using floating-point `<` needs its own rule for NaNs if the
input can contain them. See [NaN](stdlib/prelude.md#nan).

`sum()` adds the elements of an array of numbers, or of any type that is
[`Zero`](traits-and-generics.md#arithmetic-operators). It is `zero()` for an
empty array. For another start or another operation, use `reduce`:

```finch
func main() {
    let words = ["ab", "cde"]
    print(words.map { word in word.count }.sum())                  // 5
    print([2, 3, 4].reduce(1) { product, n in product * n })       // 24
}
```

**Reject** `sorted()`, `min()` or `max()` when the elements have no order.
`E0371` is at the call and names the type. Give a key or implement
`Comparable`.

```finch,compile_fail
struct Job { let priority: Int }

func main() {
    let jobs = [Job(priority: 2), Job(priority: 1)]
    _ = jobs.min() // Error: requires elements conforming to `Comparable`
}
```

Other value-returning array methods include `appending(contentsOf:)`, `inserting(_:at:)`, `removing(at:)`, `replacing(at:with:)`, `reversed()`, `flatMap`, `first(where:)`, and `join(_:)` (on `[String]`; prefer `.map { ... }.join(...)` or `fmt.joinMapped` over manual index loops). For bounded parallel mapping across green threads, see [collection parallelism](green-threads.md#collection-parallelism-parmap-parmapordered-and-parreduce).

## Dictionaries (`Dictionary<K, V>` / `Map<K, V>` / `[K: V]`)

**Reject** a key that is not `Hashable`, such as a struct `Seat` that does
not derive it, in `#{Seat(row: 1)}` or a field of type
`[[Seat: String]]`. The requirement on keys and set members applies inside
another collection or a generic type too. A `Float64` can be a key: all
[NaNs](stdlib/prelude.md#nan) are one key, and so are the two zeros.

A dictionary maps `Hashable` keys to values. `Map<K, V>` is a standard library `typealias` for `Dictionary<K, V>`, and `[K: V]` is the shorthand type syntax (`[:]` for an empty dictionary):

```finch
let limits: Map<String, Int> = ["local": 4, "remote": 8]
let updated = limits.inserting(16, forKey: "batch")

assert(limits.count == 2)
assert(updated.get("batch", default: 0) == 16)
assert(updated.containsKey("remote"))

let trimmed = updated.removing("local")
```

You can also assign through subscript syntax on a `var` dictionary:

```finch
var counts: [String: Int] = [:]
counts["hits"] = (counts["hits"] ?? 0) + 1
assert(counts["hits"] == .some(1))
```

For a local dictionary of counters, both `counts[key] = n` and
`counts = counts.inserting(n, forKey: key)` can [update in place](#updating-a-collection-in-place)
even when the keys have a `drop` method and supply their own hash.
Replacing a count keeps the first equal key. A saved copy keeps its old
counts. A key's `hash` or `equals` method can read a field or a captured
variable, so [those writes can still copy](#what-still-copies).

**Reject** `counts["hits"] += 1`. The read produces an `Int?` because the
key can be absent. The write expects an `Int`. Choose the initial value
explicitly with `??`, as above.

```finch,compile_fail
func main() {
    var counts: [String: Int] = [:]
    counts["hits"] += 1
}
```

No other operator has this form for an entry either, because an absent one
has no value to begin with. To keep an entry or add a missing one, use `??`:

```finch
var rooms: [String: [Int]] = [:]
rooms["den"] = rooms["den"] ?? []
rooms["den"] = rooms["den"] ?? [7]
assert(rooms["den"] == .some([]))
```

### Distinguishing `nil` values from absent keys (`[K: V?]`)

When a dictionary's value type is itself optional (`[String: Int?]`), subscript lookup returns `Int??`:

- `.none` — the key is **not in the dictionary**.
- `.some(.none)` (equivalently `.some(nil)`) — the key **is present**, and its stored value is `nil`.
- `.some(.some(v))` — the key is present with value `v`.

```finch
var scores: [String: Int?] = [:]
scores["Ada"] = .some(42)
scores["Ada"] = nil          // stores nil under "Ada" (does NOT delete the key)

match scores["Ada"] {
    case let .some(.some(v)) => print(f"score: {v}")
    case .some(.none) => print("present, cleared")
    case .none => print("absent")
}

scores = scores.removing("Ada") // now scores["Ada"] is `.none`
```

Notice that assigning `nil` updates the stored optional value rather than silently deleting the entry; use `.removing(_:)` to remove a key explicitly.

## Sets (`Set<T>`)

`Set<T>` stores unique `Hashable` elements with value-returning set algebra operations:

```finch
let left = #{1, 2, 3}
let right = #{3, 4, 5}

let combined = left.union(right)                // {1, 2, 3, 4, 5}
let common = left.intersection(right)           // {3}
let onlyLeft = left.subtracting(right)          // {1, 2}
let exclusive = left.symmetricDifference(right) // {1, 2, 4, 5}

assert(common.isSubset(of: left))
assert(left.contains(2))
```

`#{1, 2, 3}` is a set, as `[1, 2, 3]` is an array and `["a": 1]` a dictionary. An item that
stands there twice counts once. `#{}` is the empty set where the type is known. Without a known
type, name it: `Set<Int>()`, and in the same way `Array<Int>()` and
`Dictionary<String, Int>()`. `Set.from(_:)` makes a set of an array that you already have:

```finch
let birds = ["owl", "wren", "owl"]
assert(Set.from(birds) == #{"wren", "owl"})

var seen: Set<String> = #{}
var rows = Array<Int>()
seen = seen.inserting("owl")
rows += [seen.count]
assert(rows == [1])
```

Where a set is expected, `[1, 2]` and `[]` make one too.

**Reject** an entry with a key in a set. The error `E0100` is at the colon and shows the
brackets of a dictionary:

```finch,compile_fail
func main() {
    print(#{"owl": 1}.count) // a dictionary is `["owl": 1]`
}
```

**Reject** an empty set without a type. The error `E0353` is at the literal:

```finch,compile_fail
func main() {
    let seen = #{} // write `let seen: Set<Int> = #{}` or `Set<Int>()`
}
```

**Reject** a set where an array is expected. The error `E0371` is at the literal, and
`finch lint --fix` writes the brackets:

```finch,compile_fail
func main() {
    let rows: [Int] = #{1, 2} // an array is `[1, 2]`
    print(rows.count)
}
```

## Make ordering explicit

Finch follows a clear ordering contract across collections:

- **`Array` preserves index order.** Iteration visits elements from `0` to `count - 1`.
- **`Dictionary` / `Map` and `Set` have no order.** Loops, `keys()`, `values()`, `toArray()`, `Debug` and JSON show the entries in an order that changes from build to build. Sort when the order counts, as in `set.toArray().sorted()` or `dict.keys().sorted()`.

```finch
func main() {
    let birds = ["wren": 1, "owl": 2, "finch": 3]
    // Another order after an edit, and in a release build at every start.
    print(f"{birds.keys()!r}")
    // Always the same.
    for name in birds.keys().sorted() {
        print(f"{name}: {birds.get(name, default: 0)}")
    }
}
```

To keep the order in which you added the keys, use
[`collections.OrderedDict` or `OrderedSet`](stdlib/collections.md#ordereddict-and-orderedset).

The values of a dictionary are also released in that order. If the `drop()` of
one must run before that of another, remove them in turn or keep them in an array.

The order comes from a hash seed. All dictionaries and sets of a program share
it, but two equal ones can still differ, for example if one of them had more
entries before.

| Program | Seed |
| --- | --- |
| Release build | Random at each start. Nobody can choose keys, in JSON or a form, that all fall into one place and make a server slow |
| Debug build, and tests in both profiles | Made from the source, the profile and the target. An edit gives another order, and the same build repeats itself |
| Any program with `FINCH_HASH_SEED=17` in its environment | 17. A value that is not a whole number stops the program before `main` |

A test that passes only with some orders can fail after an unrelated edit. The
report then names the seed. See [repeating a failure](testing-formatting-and-editors.md#repeating-a-failure-that-depends-on-an-order).
Compare sorted arrays, or compare the dictionaries themselves, since `==`
ignores the order. Do not set the variable for a server, because its seed is
then no longer a secret.

For complete method tables, integer parsing and text utilities (`import strings`), and further algorithms and collections for special needs (`import collections`), see [UTF-8 Strings & Text](stdlib/strings.md) and [Collections & Containers](stdlib/collections.md).

Next, learn how to write reusable abstractions over types in [Traits, Generics, and Existentials](traits-and-generics.md).
