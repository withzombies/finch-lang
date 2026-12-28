# Finch syntax at a glance

Each example stands on its own. To try a program, save the block as
`main.finch` and run `finchc run main.finch`. For a particular word,
see the [keyword index](keywords.md).

If generated source hits `E0126`, split a deeply nested expression into
intermediate values or smaller functions. The compiler bounds both
recursive parsing and the depth of the tree it builds. A long list of
independent statements or array elements does not accumulate nesting.

One function can have at most 800 statements and `match` arms, with those
of its closures. `E0131` points to its name. The longest function of the
standard library has about 250. A generator should divide its output into
smaller functions, or put its data into an array or a dictionary. The
elements of a literal do not count.

A file can have at most 1,500 lines, with comments and blank lines. `E0132`
points to the first line too many. Such a file still fits easily into the
context of a language model, as about 18,000 tokens. The files of a folder
are one module, so declarations can move to another file there without an
import. The lint `L0014` warns from 501 lines on.

## Declarations and names

```finch
/// A seat in a theater.
pub struct Seat {
    pub let row: String
    pub let number: Int
}

impl Seat {
    pub func label() -> String {
        f"{self.row}{self.number:02d}"
    }
}

func main() {
    let first = Seat(row: "C", number: 7)
    let next = first.copy(number: 8)
    print(first.label())
    print(next.label())
}
```

This prints `C07` and `C08` on separate lines. The `struct` declares
the stored fields. The `impl` adds a method. Finch supplies construction
by field name and `copy`, which keeps every field you leave out.

* Files in a directory share a [module](modules-and-workspaces.md).
  Declarations are private to that module by default. Use `pub` to
  export one. Write `import strings` to use another module.
* A [`struct`](structs-and-classes.md) holds a value. A `class` has
  identity. An [`actor`](actors-locks-and-cleanup.md#one-turn-per-actor)
  has identity and handles one request at a time. Put methods and any
  custom `init` in `impl TypeName`.
* A `let` binding keeps its value. A `var` can be reassigned. A `let`
  reference can still point to an object whose fields change.
* Use `//` for a line comment, `///` above a declaration for documentation
  and `/* … */` for a block comment. Block comments can nest.
* Start a new statement on a new line. A line can continue inside `(…)`
  or `[…]`, after a binary operator or before a leading `.` or `?.`.

## Types and literals

Write a type after `:` and a function's result after `->`. Function
parameters and fields need types. Finch infers most local bindings.

| Form | Example | Meaning |
| --- | --- | --- |
| Named type | `Int`, `Bool`, `String`, `Seat` | A built-in type or a type in scope |
| Generic type | `Result<Seat, SeatError>` | A success value or a typed error |
| Optional | `Seat?` | A seat or `nil` |
| Array | `[Int]` | A sequence of integer values |
| Dictionary | `[String: Int]` | A mapping from strings to integers |
| Set | `Set<Int>` | Each integer at most once |
| [Tuple](basics.md#tuples) | `(String, Int)` | Bind both values with `let (name, count) = pair` |
| Function | `(String, Int) -> Bool` | A callable value with two inputs |
| Unit | `Void`, written `()` as a value | No information to return |
| Trait value | `any Reader & Send` | A value implementing both traits |
| Alias | `typealias Row = [Seat]` | Another name for an existing type |
| [Generic alias](traits-and-generics.md#fixing-one-type-argument) | `typealias Table<T> = Dictionary<String, T>` | Fix the key type and leave the value type open |

```finch
func main() {
    let (row, number) = ("C", 7)
    let available: [String: [Int]] = ["C": [7, 8]]
    let seats = available[row] ?? []
    precondition(seats.contains(number))
    precondition(#{7, 8, 7}.count == 2)

    let label = f"{row}{number:02d}"
    precondition(label == "C07")
    precondition(f"Seat {label}" == "Seat C07")
    precondition(#"row\seat"# == "row\\seat")
}
```

A dictionary lookup returns an optional. Here `?? []` supplies an empty
array if the row is missing. Use `[:]` for an empty dictionary. `#{7, 8, 7}`
is a set, and `#{}` an empty one.
In [formatted strings](strings-and-collections.md#formatting-with-f-strings),
`02d` pads a decimal integer to two digits. Without the `f`,
braces are ordinary characters. The raw string `#"row\seat"#` keeps the backslash.

Integer literals can use separators (`12_000`), hexadecimal (`0xFF`),
binary (`0b1010`) or octal (`0o755`). Write `0.5` for a `Float64`.
Use a type's `.min` and `.max` for [integer limits](stdlib/primitives-and-math.md#numeric-ranges).
Convert explicitly when combining different numeric types, as in `Int(UInt8.max)`.

## Functions, labels and closures

```finch
func price(_ count: Int, at rate: Int = 5) -> Int {
    count * rate
}

func main() {
    let regular = price(3)
    let sale = price(3, at: 4)
    let double: (Int) -> Int = { n in n * 2 }
    let totals = [regular, sale].map { amount in double(amount) }
    precondition(totals == [30, 24])
}
```

The function's name is `price(_:at:)`. The caller omits the first label,
and the body uses `rate` for the argument labeled `at:`. A parameter
written `rate: Int` would use `rate` in both places. The order of labels
matters. A single expression can supply the return value.

A [closure](functions-and-closures.md#closures) puts parameters before
`in`. A zero-argument closure can use `{ 42 }`. The first trailing
closure omits its label. Further ones keep their labels, as in
`scoped { work() } onExit: { cleanup() }`.

```finch,compile_fail
func price(_ count: Int, at rate: Int) -> Int { count * rate }

func main() {
    print(price(3, rate: 4))
}
```

**Reject** `rate:` at the call site. The declaration promises `at:`.

## Patterns and decisions

```finch
enum Status {
    case open
    case held(String)
    case sold(to: String)
}

func owner(_ status: Status) -> String? {
    match status {
        case .open | .held(_) => nil
        case let Status.sold(name) if !name.isEmpty => .some(name)
        case .sold(_) => nil
    }
}

func badge(_ status: Status) -> String {
    guard let name = owner(status) else { return "Guest" }
    return name
}

func main() {
    precondition(badge(.held("C07")) == "Guest")
    precondition(badge(.sold(to: "")) == "Guest")
    precondition(badge(.sold(to: "Ada")) == "Ada")
}
```

* `.sold(to: "Ada")` constructs a case. `case let Status.sold(name)`
  binds its payload by position. `.sold` is shorthand for `Status.sold`.
  `_` ignores a value and `|` groups alternatives.
* A [match guard](enums-and-matching.md#match-guards) uses `if` before
  `=>`. If the name is empty, Finch tries the next arm. Use `case _`
  to handle any remaining inputs.
* `if` chooses a branch. `if let name = owner(status)` binds a present
  value inside that branch. `guard let` keeps it for the rest of the
  scope and requires the `else` branch to leave. Both take an optional
  tuple apart: `if let (row, seat) = place()`.
* Use `for seat in seats` to visit items, `while ready` to repeat a
  condition and `while let seat = cursor.next()` to read until `nil`.
  `continue` skips an iteration and `break` exits the loop.

## Generics and traits

```finch
func total<S: Iterable>(_ counts: S) -> Int where S.Item == Int {
    var sum = 0
    for count in counts {
        sum += count
    }
    return sum
}

func main() {
    precondition(total([4, 7]) == 11)
    precondition(total(1...3) == 6)
}
```

`S` names a type chosen at the call site. The bound `S: Iterable` allows
a `for` loop. The `where` clause tells the compiler that each item is an
`Int`. Use `trait Reader { func read() -> String }` to declare a
capability, then `impl Reader for MyReader` to provide its methods.
See [traits and associated types](traits-and-generics.md) for complete examples.

## Question marks and errors

```finch
import strings

func seatLabel(_ number: String) -> Result<String, ParseIntError> {
    let n = Int.parse(number)?
    return .ok(f"C{n:02d}")
}

func main() {
    precondition(seatLabel("7") == .ok("C07"))
    precondition(seatLabel("seven").isErr)
}
```

| Spelling | Effect |
| --- | --- |
| `let seat: Seat?` | The type allows absence. |
| `seat?.label()` | Call the method only when the optional holds a seat. |
| `seat?.label() ?? "Guest"` | Supply a fallback when the result is absent. |
| `seat!` | Force an optional to yield its value. This traps on `nil`. |
| `fetchSeat()?` | Extract the success value or return the error from this function. |
| `(fetchSeat()?).label()` | Propagate a [`Result`](error-handling.md) before calling a method on the seat. |

## Operator order

Read the following groups from tightest to loosest. Operators in the same
group associate to the left, except `a ?? b ?? c` means `a ?? (b ?? c)`.

1. Calls, subscripts, member access and postfix `!` and `?`.
2. Prefix `-`, `!` and `~`.
3. Shifts `<<` and `>>`.
4. `*`, `/`, `%`, `&*` and `&`.
5. `+`, `-`, `&+`, `&-`, `|` and `^`.
6. Ranges `..<` and `...`.
7. Fallback `??`.
8. Comparisons `==`, `!=`, `<`, `<=`, `>` and `>=`.
9. Logical AND `&&`.
10. Logical OR `||`.

For example, `0..<n + 1` means `0..<(n + 1)` and excludes its upper
bound. `0...n` includes `n`. Use parentheses when mixing shifts and
arithmetic. Integer addition, subtraction and multiplication check for
overflow. Write `&+`, `&-` or `&*` for wrapping.

An assignment is a statement and stands below all of these. The arithmetic,
wrapping and bitwise operators have [their own](basics.md#assignments-with-an-operator), such as
`total += 1` and `bits <<= 2`.

## Parallel calls and tests

```finch
func subtotal(_ count: Int) -> Int { count * 5 }

func main() {
    par let balcony = subtotal(3)
    par let floor = subtotal(4)
    precondition(balcony + floor == 35)
}
```

[`par let`](green-threads.md) starts a child for each call. Reading the
results waits for them. Use `withScope` when the number of children
depends on the input. See [`actor` and `move`](keywords.md#contextual-words)
for sharing state and transferring ownership.

Put [`@Test`](testing-formatting-and-editors.md) above a test function and
use `#expect(...)` inside it. Run tests with `finch test` in a package.
