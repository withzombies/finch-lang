# RFC 0045: Smaller traits that compose

**Status:** Accepted by Ryan on 26 December 2026. Being built: numbers, order and the clock are done. *Today* describes the compiler at `e79c15fb` (26 December 2026). [RFC 0044 on collections](0044-collections.md) already decided `Lookup`, `Keyed`, `Indexed`, the literal traits, `Addable`, `Container`, and that one `impl` block may hold the methods of supertraits. This RFC covers every other trait, and corrects two points there.

## Summary

Ryan: "make all our existing traits smaller and compose the more powerful ones. The idea being that sometimes things like `+` don't always imply `-`, same with Ord or PartialOrd".

We looked at all 66 traits of the library and at those of `finch-wisps`. **Most are small already:** more than half demand one method. About ten should change.

| Area | Change | Example of who gains |
| --- | --- | --- |
| Numbers | `/` apart from `%`, `*` without `+`, a zero of its own | `Float64` becomes `Divisible` |
| Order | No `PartialOrd`. Generic code uses the total order | `minMax` is right with NaN |
| Clock | An instant, without a time zone | Every clock for tests |
| Streams | A link, and a reader of lines, apart | TLS, SMTP, the database drivers |
| Files | Reading apart from changing | `fs.walk` over packed files |
| Databases | Reading apart from writing | A read-only pool |
| Fewer | Five traits merged into others, six unused ones removed | Everybody who reads the list |

**A trait is split only if a real type, or a real caller, has one half without the other.** Each split below names it. Where we found none, the trait stays.

## Motivation

**A trait that is too large makes types lie.** `Clock` demands `timeZone()`. All three clocks in the tests of `finch-wisps` answer UTC, because they must answer something. None of the functions there that take a clock ask for the zone.

**Or it keeps types out.** `Float64` can divide and is not `Divisible`, because `%` comes with `/`. A read-only store cannot be a `FileSystem`, because 11 of its 15 required methods change something.

**One trait can also mean two things.** `Comparable` does for `Float64`:

```finch
import iter

func less<T: Comparable>(_ a: T, _ b: T) -> Bool { a < b }

func main() {
    let nan = 0.0 / 0.0
    print(1.0.compare(to: nan) == .less)     // true: a total order, NaN last
    print(less(1.0, nan))                    // false: the sign follows IEEE 754
    for xs in [[nan, 1.0, 2.0], [1.0, nan, 2.0]] {
        if let (low, high) = iter.minMax(xs) { print(f"{low} {high}") }   // nan nan, then 1 2
    }
}
```

The last line is a bug in our own library. The author wrote `<` in a generic function, which looks right.

## Guide-level explanation

### Numbers

```finch,ignore
pub trait Addable                { func adding(_ other: Self) -> Self }                 // a + b
pub trait Additive: Addable      { func subtracting(_ other: Self) -> Self }            // a - b
pub trait Signed: Additive       { func negated() -> Self }                             // -a
pub trait Multiplicative         { func multiplied(by other: Self) -> Self }            // a * b
pub trait Divisible              { func divided(by other: Self) -> Self }               // a / b
pub trait Remainder              { func remainder(dividingBy other: Self) -> Self }     // a % b
pub trait Zero: Addable          { static func zero() -> Self }                         // a + zero == a
```

Each sign has one trait. A function asks for the signs that it uses:

```finch,ignore
func total<T: Zero>(_ items: [T]) -> T { items.reduce(T.zero()) { sum, item in sum + item } }
func mean<T: Additive & Divisible>(_ a: T, _ b: T, two: T) -> T { (a + b) / two }
```

- `Float64` becomes `Divisible`. `money.Money` has `+` and `-` and no `Zero`, because a zero needs a currency.
- `[T]` gets `sum()` for every `T: Zero`. `bignum.NumericRing` goes. Not even `Int` implements it today.
- There is no trait for `-` alone. We found no type that has it without `+`.

### Order

**No partial order.** We looked at floats, sets, money, networks and version vectors. A generic function over a partial order can be written, and nobody has one to write. The library names such relations: `isSubset(of:)`, `checkedCompare(to:)`, `covers`.

**The rule instead:** where a type is a parameter, `a < b` is `a.compare(to: b)` and `a == b` is `a.equals(b)`, always. Where the type is written `Float64`, the signs follow IEEE 754 as today.

| | On `Float64` | In generic code |
| --- | --- | --- |
| `1.0 < nan` | `false` | `true`, NaN comes last |
| `nan == nan` | `false` | `true` |
| `[nan].contains(nan)`, `[nan] == [nan]` | | `true`, today `false` |

`Float64` can then be `Hashable`: its `==` no longer contradicts itself. Kotlin has this rule.

**Tuples, `Bool`, optionals and arrays get an order,** field by field, `false` first, `nil` first. With `sorted(byKey:)` the comparisons of two fields that `finch-wisps` writes by hand in about ten places become `sorted(byKey: { e in (e.stamp, e.node) })`.

### Clock

```finch,ignore
pub trait Clock: Send { func nowInstant() -> Instant }

pub func nowZoned<C: Clock>(using clock: C, in zone: TimeZone) -> Zoned
```

**Who uses the zone.** Only `nowZoned`, in `datetime` itself. In `finch-wisps` 37 places take a clock and none asks for its zone. The one part there that needs a zone, the timetable, takes it as an argument: `Timetable.new(queue, in: zone)`.

**Who else keeps a zone in the clock, and why.** Of the libraries we read, two do:

| | The clock gives | Zone |
| --- | --- | --- |
| [Noda Time](https://nodatime.org/3.2.x/api/NodaTime.IClock.html) | An instant | A class [`ZonedClock`](https://nodatime.org/3.2.x/api/NodaTime.ZonedClock.html) holds a clock and a zone, "effectively a convenience" |
| [Kotlin](https://kotlinlang.org/api/core/kotlin-stdlib/kotlin.time/-clock/) | An instant | An argument *(from memory)* |
| [Swift](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0329-clock-instant-duration.md) | An instant, and a sleep | Left to `Calendar` and `TimeZone` |
| [Java, 2014](https://docs.oracle.com/en/java/javase/21/docs/api/java.base/java/time/Clock.html) | An instant and a zone | In the clock |
| [Java 17](https://bugs.openjdk.org/browse/JDK-8266846) | `InstantSource`, an instant | Added because `Clock` "has two distinct aspects" and users wanted "an interface focussed only on the task of obtaining the current instant" |
| [.NET 8](https://learn.microsoft.com/en-us/dotnet/api/system.timeprovider) | UTC time, a time stamp and timers | In the provider, with a default: the zone of the machine |

**For the zone in the clock:** one value carries all that a test wants to fix, and nobody forgets the zone. .NET chose it to replace `DateTime.Now`, which is local time. **Against it:** the zone belongs to a user or a setting, and a server has one clock and many zones. With the zone in the clock, a program that forgets to choose gets the zone of the machine, and [`TimeZone.system()`](../../guide/src/stdlib/time.md) answers UTC without a word if it cannot tell. As an argument the choice is written down.

**What it costs.** `nowZoned(using: clock)` gets a second argument, and every clock for tests loses a line. `FixedClock` keeps its own `nowZoned()`, because it was made with a zone. For `SystemClock` see below. No `ZonedClock` for now: two arguments do the same, and it can be added without breaking anybody.

**A clock that a test can move.** `finch-wisps` has written the same class three times: an atomic number of milliseconds and `advance`. `FixedClock` cannot do this, because it is a value and the program under test holds a copy. So `datetime` gets `ManualClock`, a shared class with `advance(_: Duration)`.

**The zone of the machine.** `TimeZone.system()` hid a failure. With the misspelled `TZ=America/New_Yrok` a program printed times in UTC and nothing said so. Now it returns `Result<TimeZone, DateTimeError>`. An empty `TZ` and a machine without `/etc/localtime` still mean UTC, as Unix defines them. `Zoned.now()` and `SystemClock.nowZoned()` used the zone of the machine without naming it, and are gone. A program writes `Zoned.now(in: zone)`, before `Zoned.nowIn(zone)`. A command line tool that wants local time asks for the zone once, at the start. No program in `finch-wisps` uses any of the three.

**Not part of this:** waiting. .NET and Swift let the clock also decide when a sleep ends, so a test need not wait. That is a second ability and would be a trait of its own.

### Streams

```finch,ignore
pub trait ByteStream: ByteReader & ByteWriter {      // a link: two directions and an end
    func finish() -> Result<Void, IOError>
    func close()
}
pub trait BufferedByteReader: ByteReader {           // keeps what came beyond what you asked for
    func readExact(_ count: Int) -> Result<[UInt8], IOError>
    func readLine() -> Result<String, IOError>
}
pub trait ByteTransport: ByteStream & BufferedByteReader {}      // both, nothing to write
```

No generic caller uses all of `ByteTransport`. SMTP reads lines, SOCKS and DNS read an exact number, TLS wants the link. `connections.WireTransport` is the link a second time and goes. So does `flush`, which sends nothing in any transport of the library, and `WireConnector`, which is `StreamConnector`.

### Files

```finch,ignore
pub trait ReadableFiles: Send {
    func readBytes(_ path: String) -> Result<[UInt8], FsError>
    func readDir(_ path: String) -> Result<[DirEntry], FsError>
    func metadata(_ path: String) -> Result<Metadata, FsError>
}
pub trait FileSystem: ReadableFiles { ... }          // what changes something
```

`fs.walk` and `fs.glob` only read, and take `ReadableFiles`. An `fs.Root` of packed files implements it. Today it refuses every change with `.unsupported`, and `finch-wisps` walks it by hand.

A second trait, `RandomAccess`, gives a reader at any place of a file. It replaces `OpenFile`, which only the runtime can implement, and `zip.SeekableByteReader`. A ZIP on disk can then be read without loading it.

### Databases

```finch,ignore
pub trait SqlReader: Send { ... }                    // dialect, query, withRows
pub trait SqlExecutor: SqlReader { ... }             // execute, executeReturning, transactions
```

`<DB: SqlReader>` says that a function changes nothing. Of 137 functions of `finch-wisps`, 52 only read and 22 need a transaction. No signature there has to change. It needs a new operation, `executeReturning`, because `query` accepts an `INSERT ... RETURNING` today.

`withRows` and `pinned` become required. Their defaults only return an error, and all ten implementers replace them. A wrapper that forgets `pinned` compiles today, and then every transaction fails.

### Reading a value from text

```finch,ignore
pub trait FromText {
    associatedtype Failure: Display
    static func parse(_ text: String) -> Result<Self, Failure>
}
```

The only missing trait that we found. 15 types of the library have this method in this shape, and "read a number under this name, or report a mistake" is written separately in at least six places. It does not promise that `parse(f"{x}")` gives `x` back. Dates stay out, because they have several forms.

### What goes

| Trait | Why |
| --- | --- |
| `iter.StepSource` | Merged: it is `Cursor` with another method name |
| `connections.WireTransport`, `WireConnector` | Merged: they exist in `io` |
| `io.OpenFile`, `zip.SeekableByteReader` | Merged into `RandomAccess` |
| `bignum.NumericRing`, `hash.FastHasher64`, `mem.Zeroize`, `mem.BufferPool`, `regex.TextPattern` | Unused: only a few helper functions beside each take one, and only tests and examples call those |
| `dns.HostResolver` | Unused: no function takes one |
| `Default` | Its one generic function is used only by tests. `Zero` covers numbers |

The functions `encodeWith(x, using: y)`, `digestWith`, `sealWith` and `signWith` go too. Each is a second spelling of a method.

### What stays

`Cursor`, `Sequence` and `Iterable` are three real steps: a stream is only `Iterable`. `Display`, `Debug`, `Drop`, `Encode` and `Decode` have one method each. The HTTP transports, `HttpHandler`, `KvStore`, `LogSink`, `RandomSource`, `CompressionCodec`, `ByteEncoding`, `DigitalSigner` and `SignatureVerifier` stay as they are. `PingingDriver` is the pattern to copy for an optional ability: a small trait of its own, checked where it is needed.

**Not added:** a trait for closing, for a size alone, or for errors. Many types have such a method, but we found no function that would take any of them.

## Reference-level explanation

### Two corrections to RFC 0044

1. **`Indexed: Container`.** As written, `count()` and `Item` come from both traits, and a call or `C.Item` is refused as ambiguous (`E0278`, `E0240`). One trait owns each associated type, and others inherit it.
2. **A type is not both `Lookup` and `Indexed`.** `get(_:)` would exist twice, and `x[1]` could mean a key or a place. The second `impl` is refused. An `OrderedDict` that wants places gives a view with `entries()`.

### What the compiler needs first

| | Problem today | Without it |
| --- | --- | --- |
| 1 | A method below a trait with an associated type cannot name it: `func has(_ x: Self.Item)` in a trait over `Sequence` is refused for every type (`E0272`) | `Keyed`, `Indexed` and an own `contains` cannot be written |
| 2 | One `impl` block for a trait and its supertraits (accepted) | Every split breaks its implementers |
| 3 | If two traits have a method of one name, an import silently decides which is called | A new import can change a result |
| 4 | A missing bound is reported at the top: "`S` does not conform to `ABC`" | With many small traits nobody finds the one that is missing |
| 5 | `any Clock` is not `Send` although `Clock: Send` | `& Send` is repeated in 43 places |
| 6 | A trait cannot ask for a property | `items.count` for native types and `items.count()` in generic code |

**Repaired on the way:** a method of an `impl` could demand more than its trait, and a value that is not `Send` then reached two tasks. This is a bug and not part of the proposal.

### Signs in generic code

The checked program keeps the declared type of both sides. If it is a parameter, or a type that contains one, the signs call the methods of the trait. Integers and texts give the same result either way and keep their machine instruction. Only floats change. `Range.contains` on `Float64` stays IEEE.

### Rules for a new trait

They go into `AGENTS.md`:

1. One ability. A second method only if it can always be given together with the first.
2. A default must be right for every type. One that only returns an error is a missing requirement.
3. `Send` if every implementer is.
4. No trait without a generic function that takes it.
5. An associated type belongs to one trait.

## Drawbacks

- **More names.** Numbers have seven traits in place of four. The guide needs one table, by sign.
- **`a == b` can differ** between a function on `Float64` and a generic one, for NaN only.
- **Programs must change** where they implement `Clock`, `SqlExecutor` or a removed trait. We know of one large program.
- **A generic comparison of floats takes one more test.** Not measured.

## Rationale and alternatives

**A `PartialOrd` as in Rust.** Then `[f64].sort()` does not compile there, and each generic function has to choose. We found no function in either code base that would choose the partial one.

**Correct only `minMax`.** The trap stays for every other author.

**A trait `Numeric` for all signs.** A program that wants it writes two lines, `trait Numeric: Additive & Multiplicative & Divisible {}` and an `impl` for all types that have them. It works today.

**`*` with `+` as today.** No type of ours has `*` alone, so this is the weakest of the splits. It costs no new name, and a function that only multiplies says so.

**Leave `SqlExecutor` whole.** Neither application uses a read-only pool today. The gain is a signature that tells a reader that nothing changes.

## Prior art

| Language | What it does | What we take |
| --- | --- | --- |
| **Kotlin** | Signs on `Double` follow IEEE. In generic code ["`NaN` is considered equal to itself"](https://kotlinlang.org/docs/numbers.html) and greater than all others | The same rule |
| **Rust** | [`PartialOrd` and `Ord`](https://doc.rust-lang.org/std/cmp/trait.PartialOrd.html), and `f64` has only the first | The case for a split, and its daily price |
| **Swift** | [`AdditiveArithmetic`](https://github.com/swiftlang/swift-evolution/blob/main/proposals/0233-additive-arithmetic-protocol.md) was split out of `Numeric` later, for vectors | Split before there are users |
| **Java** | [`InstantSource`](https://docs.oracle.com/en/java/javase/17/docs/api/java.base/java/time/InstantSource.html) came later, beside a `Clock` that has a zone | `Clock` is only the instant |
| **Go** | [`io/fs.FS`](https://pkg.go.dev/io/fs) is read-only, and more abilities are small interfaces | `ReadableFiles` |
| **Rust** | One `impl` for a trait and its supertraits is [under discussion](https://github.com/rust-lang/rfcs/pull/3851) | We can have it from the start |

## Verification

- For each split: one type that has only the half, and one function that takes it.
- Every numeric law on every type that implements it, with random values, as `test-decimal.py` does.
- NaN: a table of every sign, direct and generic, in debug, release and the interpreter.
- The speed of a generic sort and minimum of floats, before and after.
- The SQL, driver, HTTP and `finch-wisps` suites after each step that touches them.

## Plan

1. **The compiler:** rows 1 to 6 above. *Done.* A trait asks for a property with `var count: Int`, without `{ get }`.
2. **Numbers and order.** They touch only the prelude, `bignum`, `iter` and the operators. *Done.* Differences from the text above:
   - `String` and `[T]` are `Addable` too, as [RFC 0044](0044-collections.md) asks. They are not `Zero`.
   - `Duration.zero`, a constant, is `Duration.zero()` now, because `Zero` asks for a function. It still works where a constant is needed.
   - `mem.ByteSize` got `-` and a zero, `datetime.Span` got `+`, `-`, its sign and a zero. `saturatingSub` is `subtractingClamped`, as for `Duration`.
   - `BigDecimal.pow` replaces `ringPow`. `math.sumInts` went, because `sum()` does the same.
   - `contains` of a range of floats still follows IEEE 754. So a NaN is in no range.
3. **`Clock`** with `ManualClock`, the removals, `Send` where every implementer has it, and the required methods of `SqlExecutor`. *Done.*
4. **Streams,** in one commit, because two traits with `close()` would be ambiguous. *Done.*
5. **Files,** then `RandomAccess`. *Done.*
6. **`SqlReader`** with `executeReturning`. *Done.*
7. **`FromText`.** *Done.*

Each step can land alone. The authors of `finch-wisps` get a list with each.

## Unresolved questions

None.

Ryan answered on 26 December 2026:

- **144,** the total order in generic code and no `PartialOrd`: yes.
- **145,** seven number traits and `sum()`: yes.
- **146,** an order for tuples, `Bool`, optionals and arrays, and `sorted(byKey:)`: yes.
- **147,** `Clock` gives only the instant, the zone is an argument, and `datetime` gets `ManualClock`: yes, after more research. "We've been pretty explicit on trying to avoid common date/time problems."
- **153,** `TimeZone.system()` returns an error, and nothing uses the zone of the machine without naming it: yes. "Make the system time zone return an error."
- **148,** streams and files split, without `flush`: yes.
- **149,** `SqlReader` with `executeReturning`: yes.
- **150,** a trait may ask for a property: yes.
- **151,** `Default` goes: yes.
- **152,** five traits merge, six and the `...With` functions go, `FromText` comes: yes.

## Future possibilities

- A name for a combination, `typealias Number = Additive & Multiplicative`. Only `Hashable & Send` is written often in the library, 34 times.
- Lists in `Encoder` and `Decoder`. `toml.encode` refuses a struct with a list today. This makes a trait larger and gets its own proposal.
- `struct X: Hashable` could derive `Equatable` as well.

## What was checked

Six agents read the library, the compiler and `finch-wisps`, each one area, and ran small programs with the compiler at `bc23ea74` on macOS arm64.

**Checked a second time** for this text: the NaN program above, `any Clock` and `Send`, the refusal of `Self.Item` (`E0272`), the TOML list, the functions that take each trait to be removed, and the rule of Kotlin.

**Counted** by scripts that read text and not types. The numbers for `finch-wisps` come from one agent, which corrected about 20 of 137 by hand.

**Not tried:** the new order in the compiler and its speed, the SQL and driver suites with required methods, whether `DefaultDict` and the assets of `finch-wisps` fit the new traits, and everything that needs rows 1, 2 and 6.

## References

- [RFC 0044 on collections](0044-collections.md), [RFC 0041 on operators](0041-operators-for-library-types.md), [RFC 0023](0023-streaming-queries.md)
- [Traits and generics in the guide](../../guide/src/traits-and-generics.md)
