# RFC 0031: Defaults and constants that hold whole values

**Status:** Implemented. Ryan accepted it on 24 December 2026 and answered questions 61 to 64
with yes. The guide says [what a constant can hold](../../guide/src/actors-locks-and-cleanup.md#what-a-constant-can-hold)
and describes [constants of a type](../../guide/src/structs-and-classes.md#constants-of-a-type-with-static-let).
*Today* describes the compiler at `2704fca6` and the source at `70462fb6` (December 2026).
Examples marked `ignore` show the proposed syntax. Messages under *Today* were seen. Messages
under *Proposed* are drafts.

**Different from the text:** a text literal is data in the program file, so nothing makes it. A
list or dictionary that is a default is one object too, not only one with a name. Lists inside a
constant belong to it and get no slot of their own. Equal constants of one type share an object.
In the library, `asn1` and `encoding` had no tables to replace. The static header tables of
HTTP/2 and HTTP/3 did, and are constants now.

**Measured** on Linux arm64, medians. Reading one element of a constant list takes 1.39 ns with
one task and 1.48 for each of 8. A list in a local variable goes from 0.93 to 0.99 in the same
way. Then all 24 workloads of `stress/parallel_scaling.finch`, five runs in turn on one core, against
the commit before: JSON takes 27% less time, texts 6%, dictionaries 5%. Objects, lists and
closures of one task did not change. One workload got slower. Calls on a shared object with a
literal in it take 0.25 ns more, or 6%, because each release has to look for a constant first.

The first version was up to 20% slower with small lists and f-strings, and a benchmark of
counting alone did not show it. The release was no longer inlined, and a joined text had no
room for its next part.

## Summary

A Finch constant can be a number, a text or an empty list. It cannot be a list with
something in it, or a struct. So a field, a parameter or a module cannot start with one. An
enum value cannot have a default at all, and a type cannot have a constant of its own.

Let constants grow, and use them in all of these places:

```finch,ignore
struct Rates { let sizes: [Int] = [180, 360, 720] }           // a default with content

enum Message { case hello(name: String, isMuted: Bool = false) }  // a default in a case

impl Bird { static let heaviest = 18 }                        // read as Bird.heaviest
```

**A constant is data that the compiler can write down: no code runs to make it.** That is
one rule for struct fields, enum values, parameters, module-level `let` and `static let`.
Class and actor fields keep what they do today: their default runs for each new object.

This does **not** cover `static let weight = Column.named("weight")`, the largest group of
places in our evidence, because `named` is a call. A
[small change in that library](#the-columns-of-wisp_orm) makes the column plain data. Then
it is covered. Without that change it stays a `static func`.

## Motivation

### Three limits

A default for a struct field must be a constant, and a list with content is not one:

```finch,ignore
struct Rates { let sizes: [Int] = [180, 360, 720] }

func main() { print(f"{Rates().sizes.count}") }
```

```text
error[E0301]: default value for field `sizes` must be a compile-time constant: expression is not a compile-time constant
  = help: remove the default and pass the value when you build it, for example from a `static func`
```

A struct is not a constant either, although every field of `Limit` has a constant default:

```finch,ignore
struct Limit { let most: Int = 5 }
struct Settings { let limit: Limit = Limit() }

func main() { print(f"{Settings().limit.most}") }
```

```text
error[E0301]: default value for field `limit` must be a compile-time constant: runtime function calls are not allowed in compile-time constant expressions
```

A parameter gives the same `E0301`, and a module-level `let` gives `E0405`. The value of an
enum case has no place for a default (``E0100: expected `)`, found `=` ``), and `static let` in
an `impl` is not known (``E0100: expected `init` or `func` inside `impl`, found let``).

### Classes already do something else

The guide says that a default is a compile-time constant. For classes and actors this is
not true. This program compiles today:

```finch
func next() -> Int {
    print("next runs")
    return 7
}

class Tally { var count: Int = 0 }

class Room {
    let number: Int = next()
    let tally: Tally = Tally()
    var watched: [String] = ["q", "h"]
}

func main() {
    let a = Room()
    let b = Room()
    a.tally.count = 9
    print(f"{b.tally.count} {b.number}")
}
```

It prints `next runs` twice and then `0 7`. The default runs once for each object, and each
object gets a `Tally` of its own. Only structs are checked. The comment in
[`constants.rs`](../../crates/finch-sema/src/infer/constants.rs) says "structs and
classes", but the loop below it reads only the structs. So Finch has two rules now, and
only one is written down.

### How often it matters

We counted in `stdlib/`, `examples/` and `stress/` at `70462fb6`, and in Wisps, a
web framework with two applications (`172e7d7`, 349 files). A script split the source into
words, without comments and text, and looked at declarations and calls. It does not know
types. It matches cases and structs by name, so read the numbers as close, not exact.

| What we counted | stdlib | examples | stress | Wisps |
| --- | ---: | ---: | ---: | ---: |
| Class and actor defaults that are not constants today | 125 | 1 | 70 | 18 |
| ... of these, a new `Mutex`, `Atomic` or `Semaphore` | 105 | 1 | 60 | 8 |
| Functions that only add a struct of constants to the call | 8 | 0 | 0 | 1 |
| Arguments that are a struct built from its defaults, as in `limits: Limits()` | 29 | 1 | 0 | 3 |
| Enum cases with two or more values | 64 | 3 | 6 | 59 |
| ... places that build one | 380 | 10 | 9 | 545 |
| ... places that unpack one | 171 | 3 | 2 | 170 |
| `static func` without arguments whose body is only constant data | 73 | 3 | 0 | 23 |
| `static func` that names a database column | 0 | 0 | 0 | 98 |

What this says:

- **Constants on types matter most.** 99 functions return data that never changes. In 29 of
  them the name is `new`, and their authors may prefer to keep that. The other 70 are names
  such as `Asn1Tag.integer()` and `Base64Codec.url()`. The 98 columns are read in 360 places.
- **Defaults with content matter in fewer places**, but each costs a second function.
- **For enum defaults the evidence is thin.** In 141 of 944 places a case is built with
  `false`, `nil`, `0` or something empty, and 118 of these are in tests. Many of the zeros
  are real positions, such as `.part(0, 500)`. The gain is in later changes. A new value
  breaks 944 places that build a case today, and with a default it would break none of them.

### Three real places

**A second function for one default.** The zip, tar, archive and WebSocket modules do this:

```finch,ignore
// Today, stdlib/zip/zip.finch
pub func reader<R: SeekableByteReader>(_ source: R) -> Result<ZipReader<R>, ArchiveError> {
    reader(source, limits: Limits())
}
pub func reader<R: SeekableByteReader>(_ source: R, limits: Limits) -> Result<ZipReader<R>, ArchiveError> { ... }

// Proposed
pub func reader<R: SeekableByteReader>(_ source: R, limits: Limits = Limits()) -> Result<ZipReader<R>, ArchiveError> { ... }
```

**A name for a constant.** `stdlib/asn1/tags.finch` has 13 of these in a row:

```finch,ignore
// Today, called as Asn1Tag.integer()
pub static func integer() -> Asn1Tag {
    Asn1Tag(tagClass: .universal, constructed: false, number: TAG_INTEGER)
}

// Proposed, read as Asn1Tag.integer
pub static let integer = Asn1Tag(tagClass: .universal, constructed: false, number: TAG_INTEGER)
```

**A message that grows.** The first message of a page in a video call, in
`apps/roost/src/live/messages.finch`:

```finch,ignore
// Today. A third switch breaks every page that is still open: missingKey("captions")
case hello(page: String, microphone: Bool, camera: Bool)

// Proposed. A page that was loaded before the change still gets in.
case hello(page: String, microphone: Bool, camera: Bool, captions: Bool = false)
```

One place is *not* solved, and should not be. `Idempotency.new()` in Wisps supplies a clock,
a way to tell callers apart and a memory for replies. The memory is an object that each
`Idempotency` must own alone. That is work, and a function is the right place for it.

## Guide-level explanation

### Constants

A constant is a value that you can write down completely. Numbers, text, `true`, `nil`,
lists, dictionaries, tuples, structs and enum cases are constants if all their parts are:

```finch,ignore
struct Limit { let most: Int = 5; let name: String = "usual" }

let sizes = [180, 360, 720]
let ports = ["http": 80, "https": 443]
let strict = Limit(most: 1)
```

A constant can use other constants, and it does not matter which comes first. It cannot call
a function that has a body. **Reject** this:

```finch,ignore
let started = clock.now()
```

```text
error[E0405]: module-level `let started` must be a compile-time constant, `Atomic(...)`, or `Service<State>()`
  | `now` is a function, and a constant cannot run code
```

So you never have to ask when a constant is made, whether it can fail or what it costs.
If a sum in it is too large, the program does not compile.

### Defaults

Give a field, a parameter or a value of an enum case a default with `=`. The caller may
leave it out:

```finch,ignore
struct Rates { let sizes: [Int] = [180, 360, 720] }

func open(path: String, limit: Limit = Limit()) { ... }

enum Message: Encode, Decode {
    case hello(name: String, isMuted: Bool = false)
    case bye(reason: String = "")
}

let a = Message.hello(name: "Ada")   // isMuted is false
let b = Message.bye()                // the parentheses stay
```

**Unpacking a case still names every value**, also those with a default:

```finch,ignore
match message {
    case let .hello(name, isMuted) => greet(name, quietly: isMuted)
    case let .bye(reason) => print(reason)
}
```

A pattern that leaves one out is an error, as it is today:

```finch,compile_fail
enum Message { case hello(name: String, isMuted: Bool); case bye }

func name(of message: Message) -> String {
    match message {
        case let .hello(name) => name
        case .bye => ""
    }
}
```

```text
error[E0345]: enum case `.hello` expects 2 payload arguments, found 1
  | wrong number of payload patterns
```

So a new value with a default changes nothing where the message is built. The compiler
shows each place that reads it. There somebody has to decide what it means, or write `_`.

A decoder uses the same default for a key that is missing. `{"case":"hello","data":{"name":"Ada"}}`
becomes `hello(name: "Ada", isMuted: false)`, and `{"case":"bye"}` becomes `bye(reason: "")`.

### A default for a class

A field of a class or an actor belongs to one object. Its default runs when the object is
made, so it may be an object too, such as a lock:

```finch
class Counter {
    let hits: Mutex<Int> = Mutex(0)
}

func main() {
    let a = Counter()
    let b = Counter()
    a.hits.withLock { n in (n + 5, ()) }
    print(f"{b.hits.withLock { n in (n, n) }}")
}
```

It prints `0`. Two counters never share a lock by accident.

A struct field cannot have such a default. **Reject** it:

```finch,ignore
class Tally { var count: Int = 0 }
struct Room { let tally: Tally = Tally() }
```

```text
error[E0301]: default value for field `tally` must be a compile-time constant: `Tally` is a class, and a constant cannot hold an object
  = help: remove the default and pass the object when you build the struct
```

Copies of a struct share the objects in it. So whoever builds one should see that object.

### Constants on a type

Put a constant in an `impl` with `static let`, and read it through the type:

```finch,ignore
struct Bird { let name: String; let weight: Int }

impl Bird {
    pub static let heaviest = 18
    pub static let example = Bird(name: "robin", weight: Self.heaviest)
}

func main() { print(f"{Bird.example.name} {Bird.heaviest}") }
```

It is a module-level constant whose name belongs to the type. It cannot be a counter:

```finch,ignore
impl Bird { static let seen = Atomic(0) }
```

```text
error[E0405]: `static let seen` must be a compile-time constant
  = help: declare the atomic with a module-level `let`
```

## Reference-level explanation

### What is a constant

A constant expression is one of these. New ones are marked.

- a literal of a number, Bool or text, `nil`, `[]`, `[:]`, and a tuple of constants
- the operators, conversions and integer methods that are allowed today, and `Int.max`
- the name of another module-level constant
- **new:** `[a, b]` and `[k: v]`, if the elements are constants
- **new:** `Type(...)`, if `Type` is a struct with the *generated* initializer that is
  visible here. The arguments and the defaults of omitted fields are constants
- **new:** an enum case with constant values, also in the long form `Shade.gray(1)`
- **new:** `Type.name`, if it is a `static let`, also in another module

A struct with its own `init` is not a constant, because `init` is code. These stay refused as
well, each with the reason at the exact part of the expression (proposed texts):

| In a constant | Message |
| --- | --- |
| `clock.now()` | `` `now` is a function, and a constant cannot run code `` |
| `Tag(" A ")`, with a handwritten `init` | `` `Tag` has its own `init`, and a constant cannot run code `` |
| `Tally()`, a class or an actor | `` `Tally` is a class, and a constant cannot hold an object `` |
| `{ x in x }` | `a constant cannot hold a closure` |
| `[Slug("a"): 1]`, with a handwritten `hash` or `equals` | `` comparing keys would run `Slug.equals`, and a constant cannot run code `` |
| `struct Tree { let kids: [Tree] = [Tree()] }` | `E0302`: `` making the default of `kids` needs a `Tree`, which needs this default again `` |

The last one uses the walk that finds cycles between module constants today. A constant that
doubles itself through names would grow without end. The existing limit for the size of
types stops only its tuples, so the evaluator needs a limit on the number of parts too.

*Done later.* Constants had only some operators. Ryan answered question 197 on 28 December 2026:
they have [every operator and number conversion of a function body](../../guide/src/basics.md#checked-vs-wrapping-arithmetic),
because those run no code of the program. Question 229 added joined texts, up to 1 MiB, and `??`.
Joined lists, f-strings, `if` and `match` stay refused.

### One rule for each place

| Place | Default today | Proposed |
| --- | --- | --- |
| Struct field | constant | constant, with the larger set |
| Class and actor field | any expression, for each object | the same, and the guide says it |
| Value of an enum case | none | constant |
| Parameter of a function or `init` | constant | constant |
| Derived `Decode`, key missing | the default of the struct field | the same, and that of the enum value |
| Module-level `let` | constant, `Atomic`, `Service` | the same, with the larger set |
| `static let` | none | constant |

**Names and visibility.** A default is checked where it is declared, so it may use private
names of that module. Other modules get the value and never the name. This is so today.

**`init`.** The generated initializer is public under the same rule as today: every private
field has a default. More fields can have one now, so check this when you add one. In an
`init` that you write, a field with a default is already set, and a `let` cannot be set again
(`E0325`).

**`copy`** never uses defaults. A field that you leave out keeps its value.

**Generic types.** A default may mention `T` in a type, as in `let items: [T] = []`. It
cannot make a value of type `T`, since nothing constant has that type.

**Classes.** Today the passed arguments run first and then the defaults of the other fields, in
their order. With an `init` of your own, all defaults run before its body. A default may trap or wait, like any expression in an initializer, and
`?` in it is refused (`E0361`). It does not see other fields (`E0337`). One mistake compiles
today and ends in a stack overflow. **Reject** it (proposed):

```finch,ignore
class Page { let next: Page = Page() }
```

```text
error[E0302]: the default of `next` makes a `Page`, which needs this default again
```

Only a direct cycle through defaults is found. One through a function is not.

### Enum cases

- **Building.** Labels and omitted values follow the rules for function arguments, with the
  same matcher. Values without a label are filled from the left. `.closed()` and
  `.closed(1000)` work for `case closed(Int = 1000, String = "")`, but not a text alone.
- **Parentheses stay.** `Message.bye` without them is an error today
  (``E0351: enum case `.bye` requires 1 payload argument(s)``) and stays one. Otherwise the
  same word would mean two things when a value is added.
- **As a function.** A case with values cannot be passed as a function today. That does not
  change. In a closure, `{ name in .hello(name: name) }`, the default applies.
- **Trailing closure.** The rules for calls apply. A value without a label can be a trailing
  closure today, as in `M.run(1) { 5 }`. With `case run(Int = 1, () -> Int)`, `.run { 5 }` works.
- **Matching.** A pattern names all values. A `match` stays complete when a value is added,
  since no case is new. But each pattern that unpacks this case gets `E0345`, also in other
  modules. `case _` does not. So **a new value with a default still breaks readers in other
  packages**, on purpose.
- **`Decode`.** A missing key takes the default. If *all* values have one, `data` may be
  missing too. Then a case without values can get its first one, and old messages still
  arrive. Values without a label are the keys `_0`, `_1`, as today. An explicit `null` is
  not a missing key.
- **`Encode`** writes every value, also one that equals its default, as for structs. The
  default helps a new reader with an old message. An **old reader refuses a new message**
  with `unknownKey`, unless it uses `ignoringUnknownKeys: true`. Update the readers first.

### `static let`

- It stands in an `impl` of a struct, class, actor or enum of the same module, next to
  `static func`. In the body of the type and in a trait it is refused, as today.
- The rules of a module-level constant apply, including `E0302` for cycles. Without `pub` it
  is private to the module. The type may be left out if the value shows it.
- Read it as `Bird.heaviest`, or `Self.heaviest` inside the `impl`. Not through a value, and
  not with a leading dot, because [a leading dot selects a case](../../guide/src/enums-and-matching.md#enums-with-payloads).
- **Names.** It can share its name with a field: `bird.weight` belongs to a bird and
  `Bird.weight` to the type. `static func` and fields share names in this way today.
- It can also share its name with a `static func` that needs an argument, whether the
  function is written for the type or comes from a trait. `Bird.order` reads the constant and
  `Bird.order(named: "x", among: names)` calls the function. They cannot be confused, because
  a constant cannot hold a closure. So a column may be called `order` although the trait has
  a function of that name.
- It cannot share its name with a case, another `static let` or a `static func` that can be
  called without arguments (`E0230`), also because all its parameters have defaults. `Bird.key` and `Bird.key()` side by side would mislead.
  If that function comes from a trait, the message names the trait. The help says to choose
  another name for the constant.
- So a trait that gains a static function without parameters can break a type that has a
  constant of this name, also in another package. The compiler shows the constant.
- Where only a function exists, `Bird.order` without parentheses stays the error it is today.
- **Generic types.** `impl<T> Page<T> { static let size = 20 }` is allowed and read as
  `Page<Int>.size`. A constant has no state, so nobody can tell whether two types share it.
- **`impl Trait for Type`** cannot hold one (proposed: ``put `static let` in `impl Bird` ``).
- **No atomics or services.** They are state of the process, and today one can list them by
  reading the top level of each module. One place for state, and one spelling. It also
  avoids the question whether `Page<Int>` and `Page<Text>` share a counter.

### The columns of `wisp_orm`

A model has a function for each column:

```finch,ignore
static func weight() -> Column<Bird, Float64> { Column.named("weight") }
```

`named` is a call. It also calls `kindOf<V>()`, which runs the `decode` of `V` against a
decoder that only takes notes, to learn how `V` is stored. The type of the column can have
a handwritten `decode`. This is code of the program and **not a constant under this RFC**.

But the kind follows from the type `V`, and each method of a column knows `V`. The library
can ask when the column is *used* and keep only the name:

```finch
struct Ref: Equatable, Debug { let name: String; let kind: String }

// Stands for the real one, which asks `decode`.
func kindOf<V: Decode>() -> String { "a real number" }

pub struct Column<M, V: Encode & Decode>: Equatable, Debug { pub let name: String }

impl<M, V: Encode & Decode> Column<M, V> {
    func ref() -> Ref { Ref(name: self.name, kind: kindOf<V>()) }
}

struct Bird { let weight: Float64 }

func main() {
    let weight = Column<Bird, Float64>(name: "weight")
    print(f"{weight.ref()!r}")
}
```

It prints `Ref(name: "weight", kind: "a real number")`. A column is then plain data, and the
model can say:

```finch,ignore
impl Bird { static let weight = Column<Bird, Float64>(name: "weight") }

Bird.query().filter(Bird.weight.below(20.0))
```

It costs no more than now, because `Bird.weight()` asks on every call today. The price is a
change of the three column types, 98 declarations and 360 uses. `table()` and `key()` are
requirements of the trait `Model` and stay functions. They are 34 and 32 more places.

So: **with this RFC alone, nothing changes for the columns. With the change in the library,
all 98 are covered.** We compiled the small program above. The authors of the library then
[tried the change on the real one](#what-was-checked).

### How it is built

- **Evaluator.** `eval_const_expr` returns a `ConstValue`. It gets four new forms: list,
  dictionary, struct and enum case with values. `HirExpr::from_const` turns them back into
  expressions, which every later stage knows. Only module constants are sorted by what they
  need today. Struct defaults and `static let` have to join that graph.
- **Enum cases.** The parser reads `= value` after a type. `check_enum_payload_arguments`
  compares only counts and labels today, and changes to the matcher for calls. Derived
  codecs already treat the values of a case as a hidden struct (`derive.rs`), whose fields
  have `default_expr: None`. Filling this in gives `Decode` the default through the same
  path as for structs. Only a missing `data` needs new code.
- **Package data** (`.meta`) stores defaults of fields and parameters. It gets those of enum
  values and the `static let`s, and a new format number.
- **Tools.** The formatter, hover text and generated reference show the new forms.

### Memory, and one worker or many

Today each use of a module constant builds the value again. For a number that is nothing.
Even a text is a new allocation at each use. For a table of 200 entries that is read in a loop
it would be a cost that nobody sees.

So a list, dictionary or text in a constant must become **one object for the process**. The
first use makes it and publishes it, as for module atomics now. If two tasks come at the
same time, one copy is thrown away. That is harmless, because both are equal and making one
has no effects. Nobody waits. Memory is bounded by the text of the program.

All tasks would then share one reference count, and [shared counts are slow](0027-shared-object-calls.md).
So these objects need a mark that says *never count this*. An edit makes a copy, as for each
shared list. This is a change of the object header and the riskiest part. It is a step of
its own. Until then, large values are allowed only as *defaults*. There building the value at
each use costs what the caller pays today for writing `Limits()` or `[180, 360]` himself.

The values are `Send`. Nothing is tied to a thread, waits, fails or can be cancelled.

## Drawbacks

- "Constant" becomes a larger idea. It depends on whether a struct has its own `init`, so
  **adding an `init` to a public struct can break constants in other packages**. It breaks
  every use of the generated initializer and `copy` today, so it is not a new kind of break.
- Classes and structs keep different rules. This is true today, but now it is taught.
- A default hides a decision. If two fields depend on each other, a default for one of them
  can make a wrong pair. A struct with such a rule should have none.
- A default is a promise. If it changes, old messages without the key change their meaning.
- `Bird.heaviest` and `Bird.heaviest()` will both exist in libraries during a change.
- The mark for uncounted objects touches the code that every program runs most.

## Rationale and alternatives

### Do nothing

The workaround is a second function or a `static func`. It works, and 99 functions show that
people live with it. But `E0301` says "remove the default" for something that looks as
constant as `5`, and the guide stays wrong about classes.

### Any expression, run each time a value is built

This is the rule for classes, and Swift's rule everywhere. It is one rule, simple to say, and
the machine for it exists. It would allow `let id: Uuid = uuid.v7()`. It is the strongest
alternative. Compare them where the caller cannot see it:

| Question | Constants | Any expression |
| --- | --- | --- |
| When does it run? | Never | At each construction, also inside `json.decode` |
| In what order? | No difference | After the arguments that were passed, as for classes. A rule to learn |
| Can it fail? | Only when compiling | It can trap at a line that shows `Settings()` |
| Can it wait or have effects? | No | Yes, so `Settings()` may read a file |
| What does it cost? | Nothing, after step 3 | Whatever the author wrote |
| A type that builds itself | Refused | A stack overflow, as for classes today |
| Private names | Only the value leaves | Private code runs in the caller's task |
| A class or mutex | Refused | One for each value, and copies of a struct share it |

For classes most of these do not hurt. The generated initializer of a class is private to
its module, a class is copied by nobody, and it has no derived `Decode`. The 174 locks and
atomics in our count need exactly this rule. In a struct a caller in another module meets all
of them. We found no struct that needs more than a constant. But a program that is refused
today cannot be counted, so this is weak evidence.

Constants can become expressions later without breaking a program. The other direction
breaks programs.

### One object for all, made once

This is Python's rule. All values would share a class that is used as a default. A `var` in
it would leak from one to the other, and a mutex would connect tasks that share nothing.
Finch must not do this in any form.

### Constants that call functions

`static let weight = Column.named("weight")` would work without a change in the library.
There are three ways to get it:

| | Compiler runs the call | Made once, at first use | `static var` that runs at each read |
| --- | --- | --- | --- |
| Covers the columns | Only if it can run `decode` of any type | Yes | Yes, `Bird.weight` instead of `Bird.weight()` |
| When | While compiling | At some first read | At each read, like the function |
| Several tasks | No question | One makes it and the others **wait in a read** | No question |
| Failure | A compile error inside a library | A trap at some first read, or a stored error | At each read |
| Waiting, I/O | Refused | A read can wait. If the task is cancelled, who goes on? | Allowed |
| Two that need each other | Found by the compiler | Two tasks can wait for each other for ever | Overflow |
| Rule for module state | Kept | **Broken**: any shared object could live for the process | Kept |
| Work | Large. `finch-interp` runs a later form than the checker needs, and calls need a limit on steps | Medium | Small |

The first is the natural next step, if there is need. It has a hidden price: a library that
changes the *body* of a function can break constants in other packages. Rust therefore
requires the mark `const fn`. The second hides waiting and brings back global state, which
Finch refuses on purpose. The third is honest and small, but it saves two characters
and makes a second spelling for `static func`. Work should look like a call.

Leaving the columns as functions is also a good answer. Nothing is wrong with them, except
that `Bird.weight()` looks like work.

### Enum defaults through a function

`static func hello(name: String) -> Message` can fill in the value today. It needs another
name than the case, because Finch picks the case if both exist. It does not help `Decode`.

### Patterns that ignore values with a default

Then `case let .hello(name)` would go on after `isMuted` is added, and nobody would learn
that a guest is muted. Finch promises that the compiler shows what you did not handle.

## Prior art

| System | What it does | What it teaches |
| --- | --- | --- |
| **Swift**, defaults | A property default is any expression and runs for each new value *(from memory)*. [SE-0155](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0155-normalize-enum-case-representation.md) gave enum values defaults: `case fadeIn(duration: TimeInterval = 0.3)`, built with `.fadeIn()`. | The same syntax and the same parentheses. The proposal also wanted looser patterns. That part was accepted, never built and has expired. We settle patterns first, and strictly. |
| **Swift**, `static let` | [Made at first access, only once, also with several threads](https://docs.swift.org/swift-book/documentation/the-swift-programming-language/properties/). Refused in generic types. A compiler developer [explains](https://forums.swift.org/t/static-class-stored-properties-in-generic-types/12740) that it was unclear whether `Foo<X>` and `Foo<Y>` share it. | The best spelling. The laziness costs a hidden wait, and [SE-0412](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0412-strict-concurrency-for-global-variables.md) had to add rules for global state later. A constant has neither problem and can be in generic types. |
| **Rust** | [RFC 3681](https://github.com/rust-lang/rfcs/blob/master/text/3681-default-field-values.md) allows defaults for fields of structs and of enum variants. They must be constant, so that building a value is repeatable, cheap and does not break other packages. Associated constants live in an `impl` *(from memory)*. | The same choice for the same reasons. It also allows defaults only for *named* values of a variant. We allow both, as functions do. |
| **Kotlin** | A parameter default is any expression and may [use earlier parameters](https://kotlinlang.org/docs/functions.html#parameters-with-default-values): `len: Int = b.size`. A [`const val`](https://kotlinlang.org/docs/properties.html#compile-time-constants) can only be a number, Bool or text, and on a type it needs an `object`. | Defaults that use other arguments are useful, and we give that up. Two kinds of `val`, of which only one is constant, is what we avoid. |
| **Go** | No defaults. A field starts at zero. A [proposal](https://github.com/golang/go/issues/32076) for defaults on types was closed, because a reader could no longer trust that `T{}` is the zero value. | The reader of `T()` should know what it does. With constants, it at least runs nothing. |
| **C#** | A parameter default must be constant and is [compiled into the caller](https://learn.microsoft.com/en-us/archive/blogs/ericlippert/optional-argument-corner-cases-part-four), who keeps the old one until he is compiled again. A struct with field initializers must declare a constructor, and [`default` skips it](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/builtin-types/struct#struct-initialization-and-default-values). | Finch builds a program with its packages from source, so a changed default must rebuild its callers. We test that. There must also be no second way to build a struct that skips them. |
| **Python** | A default is made once and shared. The [FAQ](https://docs.python.org/3/faq/programming.html#why-are-default-values-shared-between-objects) explains the trap. [Dataclasses](https://docs.python.org/3/library/dataclasses.html#mutable-default-values) refuse defaults that cannot be hashed, and call this "a partial solution". | The best-known regret. Do not guess whether something can change. Finch knows: a value cannot be changed through a copy, and an object is refused. |
| **Zig** | Defaults are [run by the compiler](https://ziglang.org/documentation/master/#Default-Field-Values). The manual has a section on *faulty* defaults: a `minimum` of 0.25 stays when somebody sets the `maximum` to 0.20. | A default is wrong for fields that depend on each other. The guide should show this case. |
| **Fuchsia FIDL** | [Removed defaults](https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0160_fidl_remove_struct_defaults) from its message structs. Languages did them differently, and changing one was "hard to reason about". | A default in a message is part of the protocol. `Encode` should write every value, so that the default counts only for old messages. |

The same type in two of them. Swift runs the default for each new value, Rust does not:

```swift
struct Rates { var sizes = [180, 360, 720] }
enum Message { case hello(name: String, isMuted: Bool = false) }
extension Bird { static let heaviest = 18 }
```

```rust
struct Limit { most: u32 = 5 }
struct Settings { limit: Limit = Limit { .. } }
impl Bird { const HEAVIEST: u32 = 18; }
```

## Verification

- **Accepted and refused.** One test for each row of the tables above, with the message and
  its place. Each accepted constant is compared with the same expression in a function, in
  both profiles and in `finch-interp`.
- **Each place uses the same set.** One list of expressions runs as struct default, enum
  default, parameter, module `let` and `static let`. A difference is a failure.
- **Codecs.** Missing key, missing `data`, `null`, unknown key and values without labels, for
  JSON and the other formats. A message written before a value was added must decode.
- **Other packages.** A default that uses a private name works for a caller in another
  package, also after a build from the cache. A changed default rebuilds its callers.
- **Classes.** A test for the rule that exists: each object has its own lock.
- **One object.** With many tasks reading one table: no allocation for a read, no wait and no
  shared count. An edit of a copy leaves the constant alone. Proofs for taking, releasing and
  editing an uncounted object, and a mutation that frees one. `./scripts/verify-unsafe.sh`.

What would stop it: if the mark slows ordinary counting measurably, step 3 ends. Then tables
in `static let` and module-level `let` are not worth their hidden cost and stay refused.
`static let` would hold numbers, text and structs of them.

## Plan

The sizes are guesses from reading the code.

| Step | Work | Go on if |
| --- | --- | --- |
| 1. Constants in defaults | *Done.* Lists, dictionaries, structs and enum cases as defaults of struct fields and parameters. Better reasons in `E0301`. Correct the guide about classes, and refuse a class default that makes its own class. About a week. | The shared list of expressions passes. The nine functions that add only `Limits()` and the like can go. |
| 2. Enum defaults | *Done.* Parser, matcher, `Decode`, package data and tools. With it `static let` for numbers, text, tuples, small structs and enum cases, without lists and dictionaries. A few days after step 1. | Old messages decode, and every pattern error points at its pattern. |
| 3. One object for each constant | *Done.* The mark in the object header, for text first, since every program has it. The repair of text literals, which has started on its own, may bring the part for text earlier. One to two weeks with the proofs. | Ordinary programs are not slower, and reads with 8 tasks are as fast for each task as with one. |
| 4. Lists and dictionaries in module-level `let` and `static let` | *Done.* Both together, with one evaluator. A few days. | `asn1` and `encoding` read better with it. Then decide which functions of the library change. |

`static let` with numbers, text and small structs does not need step 3, so it is part of step 2.

## Answered questions

All four were answered with yes on 24 December 2026.

**61. Should every default outside a class be a constant, and should constants grow to lists,
dictionaries, structs and enum cases?** The alternative is any expression, run for each new
value. *Recommendation: yes, constants.* Nothing hidden runs, waits or fails, and we can
still allow more later.

**62. Should class and actor fields keep defaults that run for each new object?** This is what
they do today, and the guide would say so. *Recommendation: yes.* 214 places use it, most of
them for a lock of their own.

**63. Should values of enum cases have defaults, while patterns still name every value?** A
decoder uses the default for a missing key, and for a missing `data` if all values have one.
*Recommendation: yes.*

**64. Should `static let` in an `impl` hold constants, and only constants?** Atomics and
services stay at module level, and nothing is made at first use. So `Column.named("weight")`
is not covered unless `wisp_orm` makes its columns plain data. *Recommendation: yes.*

## Future possibilities

- **Functions that the compiler can run**, marked as such, if plain data turns out to be too
  little. The columns would then work as they are.
- **`static let` as a requirement of a trait**, for `table()` in models. It needs a rule for
  generic code that reads `T.table`, and an answer to who may supply it.
- **Constant sets and closures that capture nothing.** A set has no literal today.
- **`..` in a pattern**, to say openly "and I do not care about the rest".
- **Constants in patterns**, such as `case Bird.heaviest`.

## What was checked

**Run** with `finchc` at `2704fca6` on a Mac with arm64: each example marked `finch` or
`compile_fail`, and each message under *Today*, including `E0325`, `E0337`, `E0351` and
`E0361`. Also that the class `Page` above overflows the stack, that a class default may wait
and trap, the order of class defaults, that a case wins over a `static func` of the same name if it has values, and that
a trailing closure works for a value without a label but not for one with a label.

**Read** at `70462fb6`: the evaluator and its callers, the check for `E0405`, how defaults
and module constants become machine code, derived codecs, package data, the object header
and how module atomics are published. In Wisps: `columns.finch`, `key.finch`, the messages
of Roost and the other places that are named here.

**Counted** by the script described above. The number of structs that want a richer default is
not known, because that code was never written. Nobody asked the authors which of the 99
functions they would change.

**Tried by the authors of Wisps**, not by us, after this RFC was accepted: `Column`,
`OptionalColumn` and `SecretColumn` hold only the name, and `ref()` asks `kindOf<V>()` when it
is used. They changed 101 declarations. The tests of `wisp_orm` and of five other packages
pass, with SQLite only. They did not measure the cost. Their trial also showed that a column
called `order` meets a function of the trait `Model`, and the rule for names now allows it.

**Not done.** There was no prototype when this was written. The cost of building a list at each use, and of the mark
for uncounted objects, was not measured. We did not change `wisp_orm` ourselves. Linux was not tried.
The step sizes are guesses. Prior art was read on the web, except where it says
*(from memory)*. Whether Rust's RFC has reached its stable compiler was not checked.

## References

- [Structs and classes](../../guide/src/structs-and-classes.md#memberwise-construction-and-synthesized-copy),
  [functions](../../guide/src/functions-and-closures.md),
  [enums](../../guide/src/enums-and-matching.md),
  [decoding rules](../../guide/src/json-and-rust-interop.md#strict-decoding-rules-json) and
  [module-level state](../../guide/src/actors-locks-and-cleanup.md#module-level-state-rules) in the guide.
- [Passing shared objects](0027-shared-object-calls.md), on the cost of shared counts.
- [`constants.rs`](../../crates/finch-sema/src/infer/constants.rs),
  [`bindings.rs`](../../crates/finch-sema/src/infer/constants/bindings.rs),
  [`isolation.rs`](../../crates/finch-sema/src/isolation.rs) and
  [`records.rs`](../../crates/finch-mir/src/lower_hir/records.rs).
