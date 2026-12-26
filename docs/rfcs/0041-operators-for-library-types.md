# RFC 0041: Arithmetic operators for number types of the library

**Status:** Implemented, except the mixed forms. Stages 1 and 2 are on `main` since 25 December 2026, checked on macOS arm64 and Linux arm64 and not on Linux x64, see [What was built](#what-was-built). Accepted by Ryan on 25 December 2026. Mixed forms such as `wait * 3` are left out for now, to be looked at again later. The rules are in the guide under [Arithmetic operators](../../guide/src/traits-and-generics.md#arithmetic-operators). *Today* in the text below describes Finch before this work (`main` at `2b3af194`), and code marked `ignore` shows the proposal as it was written. Ryan asked for this on 25 December 2026, while deciding on [a decimal type](0040-decimal-and-money.md).

## Summary

`a < b` works for any type that implements `Comparable`. `a + b` works only for the numbers and texts of the language. So `time.Duration` and `bignum.BigInt` are added with `adding` and `add`, and a decimal type would be too.

This proposes four standard traits, `Additive`, `Signed`, `Multiplicative` and `Divisible`. The compiler turns `+`, `-`, `*`, `/` and `%` into calls of their methods, exactly as it turns `<` into `compare(to:)` today.

```finch,ignore
let late = timeout + time.Duration.seconds(30)
let total = price + tax                          // two Decimal
let area = width * height                        // two bignum.BigInt
```

**The rules are few.** Both sides and the result have one type. Only a struct can have operators, written in its own module, and their code cannot wait or do I/O. There is no new symbol, and nothing else can be overloaded.

**They do not try to forbid a clever use.** A network library could write `IP() + TCP()`. Ryan, on a draft that left out `/` and tied `+` to a zero to prevent this: "Scapy could just do + instead, I think it's silly to avoid it, maybe there's a lint we can do instead to keep people honest." So a lint reports an operator that joins things or does no arithmetic.

## Motivation

```finch
import bignum
import time

struct Version: Equatable, Debug {
    let major: Int
    let minor: Int
}

impl Comparable for Version {
    func compare(to other: Version) -> Ordering {
        if self.major != other.major { return self.major.compare(to: other.major) }
        return self.minor.compare(to: other.minor)
    }
}

func main() {
    let old = Version(major: 1, minor: 2)
    let new = Version(major: 1, minor: 10)
    print(f"{old < new} {old == new} {(old...new).contains(Version(major: 1, minor: 5))}")   // true false true

    let wait = time.Duration.seconds(90).adding(time.Duration.seconds(30))
    let big = bignum.BigInt.fromInt(6).mul(bignum.BigInt.fromInt(7))
    print(f"{wait.asSeconds()} {big.toString()} {wait < time.Duration.seconds(60)}")         // 120 42 false
}
```

Comparing has operators and adding has not. What a type of the library has today:

| Written | Comes from | Works for a type of the library |
| --- | --- | --- |
| `==`, `!=` | `Equatable` | Yes |
| `<`, `<=`, `>`, `>=`, `a...b`, `sorted()` | `Comparable` | Yes |
| `f"{a}"`, `f"{a!r}"`, a key of a dictionary | `Display`, `Debug`, `Hashable` | Yes |
| `+`, `-`, `*`, `/`, `%`, `<<`, `&` | The compiler, for its own numbers and texts | No: `E0356`, "this operator is not defined for `Duration`" |
| `-a` | The same | No: `E0354` |

Who meets this: everybody who adds two durations, two large numbers or two prices. A sum of prices is the most common line of a program with money, and `a.add(b).add(c).mul(d)` hides a formula that `(a + b + c) * d` shows. Java and Go have no operators for such types, and their `BigDecimal` and `big.Int` are known for it.

## Guide-level explanation

### Using them

A type that is a number has `+`, `-` and `*`, with the rules of `Int`:

```finch,ignore
import bignum
import time

func main() {
    let a = bignum.BigInt.fromInt(6)
    let b = bignum.BigInt.fromInt(7)
    print(f"{a + b} {a * b} {-a} {a - b}")                            // 13 42 -6 -1

    var wait = time.Duration.seconds(90)
    wait += time.Duration.seconds(30)                                 // the same as wait = wait + …
    print(f"{wait.asSeconds()}")                                      // 120
}
```

Both sides are of one type, and so is the result. Finch does not mix kinds of numbers anywhere, and not here: `wait + 30` is an error, and three times a duration stays `wait.scaled(by: 3)`.

### Giving them to a type

```finch,ignore
pub struct Meters: Equatable, Debug {
    let value: Int
}

impl Additive for Meters {
    func adding(_ other: Meters) -> Meters { Meters(value: self.value + other.value) }
    func subtracting(_ other: Meters) -> Meters { Meters(value: self.value - other.value) }
}
```

Now `a + b` and `a - b` work for two `Meters`. Without the operators nothing new is needed: the trait and `impl` above, written out in a program, compile today, and `a.adding(b)` runs.

**You implement a trait, and never an operator.** There is no way to write a function called `+`. A trait fixes what the operator takes and gives, as `Comparable` fixes that `<` gives a `Bool`.

| Trait | Needs | Gives | For |
| --- | --- | --- | --- |
| `Additive` | `adding`, `subtracting` | `a + b`, `a - b`, `+=`, `-=` | Lengths, durations, amounts of money |
| `Signed`, after `Additive` | `negated()` | `-a` | What can be below zero |
| `Multiplicative`, after `Additive` | `multiplied(by:)` | `a * b`, `*=` | Numbers. Not lengths: metres times metres are not metres |
| `Divisible`, after `Multiplicative` | `divided(by:)`, `remainder(dividingBy:)` | `a / b`, `a % b`, `/=`, `%=` | Numbers with one right division, such as `BigInt`. It stops the program for zero, as that of `Int` does |

### What is refused

**Reject** two types, a class, and a method that waits:

```finch,ignore
let longer = wait + 30                 // no: a Duration and an Int. Write wait + time.Duration.seconds(30)
impl Additive for Connection { … }     // no: Connection is a class

impl Additive for Report {
    func adding(_ other: Report) -> Report { upload(self, other) }   // no: upload waits for the network
    …
}
```

Each is an error, at the operator, at the `impl` and at the call of `upload`. The first gives `E0356` today, and should then name the type that was expected. The texts are not written yet.

### The lint

A type that joins two things with `+` compiles. `finch lint` reports it:

```finch,ignore
struct Packet { let layers: [Layer] }

impl Additive for Packet {
    func adding(_ other: Packet) -> Packet { Packet(layers: self.layers + other.layers) }
    func subtracting(_ other: Packet) -> Packet { precondition(false, "no"); return self }
}
// warning[L0031] operator-not-arithmetic: `adding` joins the `layers` of both sides.
//   `+` is for numbers. Give this a name, such as `over(_:)`.
// warning[L0031] operator-not-arithmetic: `subtracting` always stops the program.
```

It reports an operator method that

- joins a collection or a text of one side to that of the other,
- always stops the program, or never reads its other side.

The wording and the number are drafts. It is silenced like every lint, with `// finch-lint: allow(operator-not-arithmetic)`. It reads the body of the method and does not guess from names. What it cannot see, such as a type that hides its list behind a function, it does not report.

## Reference-level explanation

### The traits

```finch,ignore
pub trait Additive {
    func adding(_ other: Self) -> Self
    func subtracting(_ other: Self) -> Self
}
pub trait Signed: Additive {
    func negated() -> Self
}
pub trait Multiplicative: Additive {
    func multiplied(by other: Self) -> Self
}
pub trait Divisible: Multiplicative {
    func divided(by other: Self) -> Self
    func remainder(dividingBy other: Self) -> Self
}
```

They are known without an import, like `Comparable`. The compiler knows them by their declaration and not by their name.

### The rules

1. **A fixed list.** `+`, `-`, `*`, `/`, `%`, unary `-`, and the five assignments such as `+=`. Nothing else can be given to a type: no `<<`, `&`, `|`, `[]`, `()`, no new symbol and no order of signs.
2. **Only through the traits.** `a + b` is `a.adding(b)`, `a - b` is `a.subtracting(b)`, `a * b` is `a.multiplied(by: b)`, `a / b` is `a.divided(by: b)`, `a % b` is `a.remainder(dividingBy: b)`, `-a` is `a.negated()`.
3. **One type.** Both sides and the result are `Self`. So the compiler looks at the left side, finds the one method and requires the right side to be the same type. There is no list of candidates to try.
4. **`a += b` is `a = a + b`,** always. It cannot be defined apart.
5. **Only a struct.** A struct has an immutable receiver, so `a + b` cannot change `a` or `b`. A class or an actor cannot implement these traits, for three reasons:
   - **`a += b` would mislead.** It is `a = a + b`, so `a` then names a new object, and every other holder of the old one sees no change. Python's lists do the opposite, and both surprise somebody.
   - **A class may be changed by the method.** `a + b` could then alter `a`.
   - **A shared class or an actor waits its turn,** which rule 7 forbids behind a sign.

   A class whose fields never change has none of these problems. Allowing it later breaks no program, and taking it away would.
6. **Only in the module of the type.** The traits belong to the language, so by [the rule for traits](../../guide/src/traits-and-generics.md) only the module that defines a type can give it an operator. Nobody adds `+` to somebody else's type.
7. **No hidden waiting.** Finch keeps the cost of work visible, and a sign must not hide a wait. The methods must not suspend, block, spawn or call what the compiler cannot see, searched through everything they call. They may allocate, since a large number needs memory, and they may stop the program, as `+` of `Int` does for an overflow. The compiler has this search already, for the actions at the end of a scope (`exit_check.rs`), with a stricter list. Whether it can be asked for this weaker list was not read.
8. **Texts stay as they are.** `"a" + "b"` is the compiler's own, and `String` is not `Additive`.

`Int`, its sized relatives and `Float64` implement the traits, so that generic code can add:

```finch,ignore
func total<T: Additive>(_ items: [T], from start: T) -> T {
    var sum = start
    for item in items { sum += item }
    return sum
}
```

For them the compiler writes the same machine instruction as today.

### What is checked, and what is not

**The compiler checks the shape.** One type, a struct, its own module, no waiting. **The lint checks the two plainest abuses.** **Nobody checks the meaning:** the compiler cannot know that `adding` adds. The documentation of the traits states what a reader may expect: `a + b == b + a`, `(a + b) - b == a` unless it stops, and `(a / b) * b + a % b == a`.

What the shape alone excludes, compared with the libraries that Ryan named:

| Rule | Excludes |
| --- | --- |
| The fixed list | Output with `<<`, queries with `\|` and `&`, calls and indexes as a small language |
| One type | A path and a text, `==` that gives a query and no `Bool`, a packet and a text |
| A struct, its own module | Changing a shared object with a sign, operators on foreign types |
| No hidden waiting | I/O behind a sign |

A packet plus a packet passes all four, and is left to the lint.

### For the whole machine

An operator is a call of a method on values. It shares nothing, waits for nothing by rule 7, and may run in any task on any thread. Memory is that of the result. With one worker and with many it does the same.

### What it costs

- **In the compiler:** one path beside that of `<`. The types of both sides are known before the operator is looked at, so checking stays one step for each operator. Swift's checker can need [exponential time](https://github.com/apple/swift/blob/main/docs/TypeChecker.md), and its maintainers [name the lists of candidates](https://forums.swift.org/t/roadmap-for-improving-the-type-checker/82952) as the cause. There are none here. This is reasoning and was not measured.
- **In a program:** a call of a method, which the compiler can put in place like any other.
- **`a += b` for a large number** builds a new value. Finch's values that are owned alone are changed in place already, and whether that reaches a `BigInt` here was not checked.

### The library

| Type | Gets | Keeps as methods |
| --- | --- | --- |
| `bignum.BigInt` | `+`, `-`, `*`, `/`, `%`, unary `-` | `div` and `rem` with a `Result`, the Euclidean division |
| `bignum.BigUInt` | `+`, `-`, `*`, `/`, `%` | The same |
| `bignum.BigDecimal` | `+`, `-`, `*`, unary `-` | `div(by:scale:rounding:)`. It has no one right division |
| `time.Duration` | `+`, `-`, unary `-` | `scaled(by:)`. Durations times durations are not a duration |
| `Decimal` of [the other RFC](0040-decimal-and-money.md) | `+`, `-`, `*`, unary `-` | `div(by:scale:rounding:)` |
| `money.Money` | `+`, `-`, unary `-`. Two currencies stop the program | `scaled(by:)`, `checkedAdd` |

`bignum.NumericRing` and `ringSum` say the same as `Multiplicative` and are replaced by it. `add`, `sub` and `mul` of the large numbers become `adding`, `subtracting` and `multiplied(by:)`. Both are changes that break programs, and go on the list for the next install.

## Drawbacks

- **A reader of `a + b` no longer knows that it is one instruction.** It may allocate and may be slow. Zig refuses operators [for this reason](https://ziglang.org/learn/overview/).
- **The meaning is not checked,** and a lint can be silenced. A library that wants `+` for its own small language gets it.
- **`/` stops the program for zero,** in one more place than today.
- **Honest cases are refused:** `wait * 3`, `end - start` as a duration, a price times a rate, a vector times a number. Kotlin, Swift, Rust and C# all allow them. See question 101.
- **Method names of `bignum` change.**

## Rationale and alternatives

- **Do nothing.** `a.add(b).mul(c)` for ever, and a decimal type that nobody likes to use.
- **A library instead of a language change.** Not possible: the methods exist today, and only the compiler can read a `+`.
- **`Decimal` as a number of the language,** with its own operators. No new rule, but the next type asks for the same: `Duration` and `BigInt` have the same need. Ryan first proposed it, and then this.
- **One type that the compiler knows by name.** The same objection, and a special rule besides.
- **Operators as functions,** `static func + (a: Self, b: Self) -> Self`, as in Swift and C#. Then somebody asks for a second `+` with another type, and Finch has [no overloading by type](../../guide/src/functions-and-closures.md).
- **Free types for the right side and the result,** as Rust's `Add<Rhs>` with `Output`. It allows `wait * 3`. It also allows a path and a text, and gives the compiler candidates to choose from.
- **One trait for all, like Haskell's `Num`.** Then a duration must have a `*`.
- **Rules that make a clever use impossible:** no `/`, and `+` only with a zero and a subtraction. The first draft. A library gets around both with a `subtracting` that makes no sense, and honest types pay: `BigInt` loses `/`, and `Money` loses `+` because it has no zero without a currency. Ryan turned it down.
- **No lint.** Then nothing at all speaks against `IP() + TCP()`.

## Prior art

Read on 25 December 2026 through a research agent, which opened the linked pages. Its links were not opened a second time.

| System | What it does | What it teaches |
| --- | --- | --- |
| **Kotlin** | [A fixed set of names](https://kotlinlang.org/docs/operator-overloading.html), `plus`, `times` and so on, "for the predefined set of operators". The types are free | A fixed list is enough to stop new signs. It does not stop two types |
| **Swift** | `AdditiveArithmetic` with `zero`, `+` and `-` for `Self` *(from memory)*. Also free operators and new signs, and a checker that can need exponential time | The trait is nearly our `Additive`. The rest is the warning |
| **Rust** | [Only operators with a trait](https://doc.rust-lang.org/std/ops/index.html), with free types. Its guidelines: ["implement `Mul` only for an operation that bears some resemblance to multiplication"](https://rust-lang.github.io/api-guidelines/predictability.html). [`Duration`](https://doc.rust-lang.org/std/time/struct.Duration.html) has `+`, `-` and `* u32`, and no `Duration / Duration` | Meaning stays a matter of manners there too. A duration lives well without most signs |
| **C#** | Operators are static, in the type itself, and [in pairs](https://learn.microsoft.com/en-us/dotnet/csharp/language-reference/operators/operator-overloading). The guidelines: ["DO define operator overloads in structs that represent numbers"](https://learn.microsoft.com/en-us/dotnet/standard/design-guidelines/operator-overloads), "DO NOT be cute" | Structs that are numbers, in their own type: rules 5 and 6. Its newer traits [do not join `*` and `/`](https://learn.microsoft.com/en-us/dotnet/standard/generics/math) |
| **Python** | Every sign, with two types. [scapy](https://scapy.readthedocs.io/en/latest/usage.html): "the `/` operator has been used as a composition operator between two layers". Paths got `/` because it ["came out first in a poll"](https://peps.python.org/pep-0428/). SQLAlchemy's [`==` gives a piece of SQL](https://docs.sqlalchemy.org/en/20/core/operators.html) | What Ryan does not want |
| **C++** | Everything. Overloaded `&&` and `\|\|` ["lose short-circuit evaluation"](https://en.cppreference.com/w/cpp/language/operators). Google's rules: ["only on your own types"](https://google.github.io/styleguide/cppguide.html) | Rule 6, and a closed list |
| **Go** | None: ["things are simpler without it"](https://go.dev/doc/faq). So [`z.Add(x, y)`](https://pkg.go.dev/math/big) for large numbers. [A proposal](https://github.com/golang/go/issues/27605) with one type, the same package and no mutation is open since 2018 | The price of none. Somebody else arrived at nearly these rules |
| **Java** | None. Its architect on general operators: "a hard 'no'", and only for numeric value types is it [being considered](https://mail.openjdk.org/pipermail/amber-dev/2025-September/009389.html) *(seen as a search result only)* | The same narrow door |
| **Haskell** | [`Num`](https://hackage-content.haskell.org/package/base-4.22.1.0/docs/GHC-Num.html) has `+`, `-` and `*` in one class, with one type | One type works. One class for all does not |
| **Zig, Odin, Elm** | None. Odin: ["very easily abused"](https://odin-lang.org/docs/faq/). Elm [took its free operators away](https://gist.github.com/evancz/769bba8abb9ddc3bf81d69fa80cc76b1): "it is really lovely to be able to show up in any codebase and know what is going on" | The drawback above is real |
| **D** | All comparisons [from one method](https://dlang.org/spec/operatoroverloading.html), and `&&` and `\|\|` closed | What Finch has for comparing already |

Adding two durations in three of them:

```kotlin
val late = timeout + 30.seconds                     // Kotlin, from memory
```

```go
late := timeout + 30*time.Second                    // Go: only because a Duration is an integer
```

```java
Duration late = timeout.plus(Duration.ofSeconds(30));   // Java
```

## Verification

- For each trait and each number type: the operator gives what the method gives, in the built program and in the interpreter.
- `Int` and `Float64` produce the same machine code as before, for `+`, `-`, `*` and `+=`. **If a workload of `scripts/test-scaling.py` gets slower, the stage does not land.**
- The time of the compiler for the longest expression of the test suite does not grow, and one expression of 200 `+` compiles in a time that grows with its length.
- Refused, each with its place: two types, an `impl` for a class, an `impl` outside the module of the type, a method that waits, `Additive` for a text.
- The lint reports the `Packet` above twice, and reports nothing in the standard library.
- The laws, as property tests in the library for every type that gets an operator.
- The lists of [incomplete input](../../stress/README.md#incomplete-editor-input) with half-written operators.

## Plan

| Stage | Work | Must be true to go on |
| --- | --- | --- |
| **1. The traits and the compiler** | *Done.* The four traits. The operators and their assignments for types that implement them. `Int` and `Float64` implement them. The messages, the lint, the guide | Built-in numbers are as fast as before. All checks of the compiler pass on three platforms |
| **2. The library** | *Done.* `BigInt`, `BigUInt`, `BigDecimal`, `time.Duration`. `NumericRing` goes. The list of breaking changes | Stage 1 |
| **3. Later, if asked for** | The two mixed forms of question 101 | A decision of its own |

`Decimal` was built after stage 1 and has its signs from the start.

### What was built

The build differs from the text above in these points:

- **`NumericRing` stays, smaller.** It is now `trait NumericRing: Multiplicative` with `zero()`, `one()` and `isZero()`. `ringSum` and `ringPow` need a zero and a one, which the four traits do not have.
- **`Float64` is not `Divisible`.** It has `/` and no `%`, and the trait asks for both.
- **`time.Duration` is `Additive` and not `Signed`.** A duration is never negative. `a - b` stops the program if `b` is longer, and `BigUInt` does the same below zero. `subtractingClamped` is the form that stops at zero.
- **The rule of place is per package,** as for every trait: the package of the type, since the traits belong to the language.
- **The check for waiting** follows named calls. It does not follow a closure that is passed in, or a call through `any Trait`.
- **Renamed in `bignum`:** `add`, `sub` and `mul` are `adding`, `subtracting` and `multiplied(by:)`, and `checkedSub` and `checkedMul` are `checkedSubtract` and `checkedMultiply`.
- **New codes:** `E0280` for a class, actor or enum that implements one of the traits, `E0446` for a method that can wait, and the lint `L0031`.

Not done: the comparison of the machine code for `Int` and `Float64` before and after, the time to compile a long chain of `+`, and every check on Linux x64.

## Assignments for every operator

Accepted by Ryan on 26 December 2026. *Done.*

**The rule:** if `a op b` can be stored in `a`, then `a op= b` exists and means `a = a op b`. The place on the left is evaluated once.

| Group | Today | New |
| --- | --- | --- |
| Arithmetic | `+=` `-=` `*=` `/=` `%=` | |
| Wrapping | | `&+=` `&-=` `&*=` |
| Bits | | `&=` `\|=` `^=` `<<=` `>>=` |
| Default | | `??=` |
| Logic | | `&&=` `\|\|=` |

- **`??=`, `&&=` and `\|\|=` evaluate the right side only if it is needed,** as `??`, `&&` and `\|\|` do. `rooms[name] ??= []` is `rooms[name] = rooms[name] ?? []`: the entry exists afterwards.
- **Comparisons and ranges have none.** `a < b` gives a `Bool` and `a..<b` a range, so the result has another type than `a`. `<=` and `>=` stay comparisons.
- **The compiler has one table** from the assignment to its operator, and the rest follows from the operator. A new operator gets its assignment with one line. A test goes through all operators, so none is forgotten.
- **To watch:** `>>=` after a type with two closing brackets, as in `let x: Box<Box<Int>>= y`, and `??=` after an optional of an optional. The parser already splits `>>` there and has to do the same for these.

What was built differs from this text, or adds to it, in these points:

- **`x ??= y` on an optional stores `.some(y)`.** Read strictly, the rule excludes it: `x ?? y` is a `T`, and Finch does not store a `T` in a `T?`. Only a dictionary entry would be left, because reading one gives an optional and storing one does not. The value after `??=` has the type that it has after `??`.
- **A store that changes nothing does not happen.** If the entry exists, `rooms[name] ??= []` hashes the key once and leaves the dictionary alone.
- **A dictionary entry has no other assignment,** as before. It reads as an optional.
- **`Box<Int>= y` is accepted as well,** and `finch fmt` writes a space there.
- **The right side of `&&`, `||` and `??` can be skipped, and the check for variables without a value did not know that.** It accepted `on && (if a { late = 1; true } else { late = 2; false })` as a certain assignment of `late`. It now refuses to read `late` afterwards, for these operators and for their assignments.

## Unresolved questions

- **98.** **Operators only through standard traits, with one type on both sides and as the result, as comparing works today?** **Answered:** yes.
- **99.** **Does `+` come together with `-`, and with nothing more?** **Answered:** yes.
- **100.** **`/` and `%` through a trait `Divisible`, which stops for zero as `Int` does, and a lint in place of stricter rules?** **Answered:** yes.
- **101.** **No mixed forms at first, so `wait.scaled(by: 3)` and not `wait * 3`, and no `end - start` that gives a duration?** **Answered:** "yes for now, revisit later". If they are missed, two closed traits can follow: one for a type times its one kind of factor, one for a point and its distance. Every other language with operators allows these.
- **102.** **Only structs, only in the module of the type, and no waiting in the methods?** **Answered:** yes, "struct only". The reasons are under rule 5.
- **103.** **Do `Int` and `Float64` implement the traits, and does `bignum.NumericRing` go, with `add` renamed to `adding`?** **Answered:** yes, "there are no existing programs".
- **139.** **Should the bit and wrapping operators get their assignments?** **Answered** on 26 December 2026: every operator should. "All operations that are some symbol followed by an equals should exist as the updated replacement shorthand version." See [assignments for every operator](#assignments-for-every-operator). Built.

## Future possibilities

- A literal for a type of the library, such as `let rate: Decimal = 0.0725`, read from its digits. It needs a way for a library to check a literal while the program is built.
- `sum()` for a list of any `Additive`.
- A function for tests that tries the expectations of a trait on given values.

## What was checked

- **Run, the installed Finch** (`finchc` 0.1.0, runtime sources `d95e2484b3de1ca2`), macOS 27.2.1 arm64: the program under *Motivation*. Every row of the table of what works today, and the refusals `E0356`, `E0354`, `E0342` and `E0359` for a struct. A trait `Additive` with `adding` and `subtracting`, implemented for a struct and for `Int` and used in a generic function, as a trait of a program. `+=` for `Int` and `String`. The newest lint of the guide is `L0030`.
- **Read:** in `finch-sema`, that `==` and `<` require `WellKnown::Equatable` and `WellKnown::Comparable` in `infer/expr.rs`, that `compare(to:)` is declared in `collect/prelude.rs` and lowered in `finch-mir`, and that `exit_check.rs` exists. `stdlib/bignum` and `stdlib/time` for the methods of today.
- **Read through an agent:** everything under *Prior art*.
- **Not tried:** any change in the compiler. The lint. The search for waiting with the weaker list. What `Int` costs as an `Additive`. Compile times.
- **From memory:** the Kotlin and Go lines, and Swift's `AdditiveArithmetic`.

## References

The linked pages, and [Exact decimals of a fixed size, and money that knows its currency](0040-decimal-and-money.md).
