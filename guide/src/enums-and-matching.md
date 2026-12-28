# Enums, Optionals, and Pattern Matching

A `match` expression chooses a value. You can match an exact number,
[check a range with a guard](#match-guards), [unpack an enum](#qualifying-a-case-and-testing-its-payload)
or [handle several cases together](#or-patterns-wildcards-and-multi-statement-arms).
Finch checks that you handled every possible input.

## Enums with payloads

An `enum` defines a closed set of cases, each of which may carry associated payload values:

```finch
pub enum JobStatus: Equatable, Debug {
    case queued
    case running(Int)
    case completed(Int)
    case failed(String)
}
```

When the expected enum type is known from context (such as a function return type, parameter type, or variable annotation), use **leading-dot syntax** instead of repeating the enum name:

```finch
# pub enum JobStatus: Equatable, Debug {
#     case queued
#     case running(Int)
#     case completed(Int)
#     case failed(String)
# }
func startStatus(for worker: Int) -> JobStatus {
    if worker <= 0 {
        return .queued
    }
    return .running(worker)
}
```

A leading dot selects a case. To call a static function that returns the enum,
write the type name, such as `JobStatus.start(for: 1)`.

### Naming payload values

Use labels to distinguish values of the same type. Supply them in order
when constructing the case. A pattern binds the values by position, so
you can choose local names.

```finch
enum Trip {
    case route(from: String, to: String)
}

func main() {
    let trip: Trip = .route(from: "Cork", to: "Dublin")
    match trip {
        case let .route(start, end) => precondition(start == "Cork" && end == "Dublin")
    }
}
```

**Reject** `Trip.route("Cork", "Dublin")` because the declaration requires
`from:` and `to:`. Each label must be unique. Labels also name the
[encoded fields](json-and-rust-interop.md#enum-cases-on-the-wire).

### Defaults for payload values

A value of a case can have a default, as a parameter can. Leave it out when you make the
case, and Finch puts the default there:

```finch
enum Border: Equatable, Debug {
    case none
    case line(width: Int = 1, color: String = "black")
}

func main() {
    let borders: [Border] = [.none, .line(), .line(color: "red")]
    precondition(borders[1] == .line(width: 1, color: "black"))
    match borders[2] {
        case let .line(width, color) => print(f"{width} {color}")
        case .none => print("no border")
    }
}
```

A case follows the rules of [a call](functions-and-closures.md), so a closure as the last value
can stand after the parentheses. The default is
[a constant](actors-locks-and-cleanup.md#what-a-constant-can-hold). The finished
value does not remember what was left out, so a pattern still names each value of the case.

**Reject** a case without parentheses if it has values, also when all of them have a default.
Finch reports `E0351` and suggests `.line()`.

```finch,compile_fail
enum Border { case line(width: Int = 1) }

func main() {
    let border: Border = .line
}
```

Adding a value with a default to a case is a way to extend a message. The decoder
[accepts old messages](json-and-rust-interop.md#adding-a-value-to-a-case) without it.
Patterns for this case need a change, and the compiler points to each one.

### Recursive values

An enum can describe a tree. Put a branch's children in an array. The
enum stores a fixed-size array handle and the children live in the
array's storage. This is also how the [regex builder](stdlib/security-and-text.md#build-a-pattern-from-parts)
lets a group contain more pattern parts.

```finch
enum Tree {
    case leaf(Int)
    case branch([Tree])
}

func sum(_ tree: Tree) -> Int {
    match tree {
        case let .leaf(n) => n
        case let .branch(children) => {
            var total = 0
            for child in children {
                total += sum(child)
            }
            total
        }
    }
}

func main() {
    let tree: Tree = .branch([.leaf(3), .branch([.leaf(4)])])
    precondition(sum(tree) == 7)
}
```

**Reject** a case that stores another whole value of the same type
directly. The compiler reports `E0374` at the case because there is
no finite amount of space for that layout.

```finch,compile_fail
enum Chain {
    case end
    case next(Chain)
}
```

A struct field has the same constraint. `Chain?` still needs space for
a complete `Chain`. A class reference or an array breaks the cycle.

## Exhaustive `match` expressions

`match` inspects a value and branches on its structure. It is an expression, so you can assign its result directly to a binding or return it from a function:

```finch
# pub enum JobStatus: Equatable, Debug {
#     case queued
#     case running(Int)
#     case completed(Int)
#     case failed(String)
# }
func describe(_ status: JobStatus) -> String {
    return match status {
        case .queued => "waiting in queue"
        case let .running(workerId) => f"running on worker #{workerId}"
        case let .completed(items) => f"finished {items} items"
        case let .failed(reason) => f"failed: {reason}"
    }
}
```

Every `match` must be **exhaustive**. If you add a case to `JobStatus`,
the compiler points to each `match` that still needs to handle it.

## Matching an integer

An integer pattern must fit the type of the value you match. For example,
an `Int8` can hold every integer from `-128` through `127`.

```finch
func isLimit(_ sample: Int8) -> Bool {
    match sample {
        case -128 => true
        case 127 => true
        case _ => false
    }
}

func main() {
    precondition(isLimit(Int8.min))
    precondition(isLimit(Int8.max))
    precondition(!isLimit(0))
}
```

**Reject** `case 256` below. Finch reports `E0347` at `256` because a
`UInt8` only holds values from `0` through `255`. Use `case 0` if you
mean to match zero.

```finch,compile_fail
func isZero(_ byte: UInt8) -> Bool {
    match byte {
        case 256 => true
        case _ => false
    }
}
```

## Match guards

Use a **pattern** to pick out a value, then add `if` to test a condition.
That condition is the **match guard**. For example, suppose you want
one answer for 0 through 5, another for exactly 6 and a third for every
other integer.

```finch
enum MyEnum: Equatable {
    case first
    case second
    case third
}

func classify(_ myVar: Int) -> MyEnum {
    let good: MyEnum = match myVar {
        case let n if (0...5).contains(n) => .first
        case 6 => .second
        case _ => .third
    }
    return good
}

func main() {
    precondition(classify(-1) == .third)
    precondition(classify(0) == .first)
    precondition(classify(5) == .first)
    precondition(classify(6) == .second)
    precondition(classify(7) == .third)
}
```

Finch evaluates `myVar` once and tries the arms from top to bottom.
The first arm whose pattern matches and whose guard is true supplies
the result. Follow the value `6` through that code.

1. `case let n` binds `n` to `6`. The range test is false, so Finch
   continues to the next arm.
2. `case 6` matches the literal. The expression `.second` supplies the
   value of `good`.
3. Finch skips `case _`. This wildcard is the fallback for anything
   that reaches it, including negative numbers.

A guard can be any `Bool` expression. `n >= 0 && n <= 5` works here
too. Several patterns can [share one guard](#sharing-a-guard-across-alternatives).

A [closed range](stdlib/ranges.md) like `0...5` includes 5.
`0..<5` stops before 5. Finch accepts ranges as expressions in guards.
Direct range patterns such as `case 0..5` and `case 0...5` are invalid.
Use `case _ =>` for the fallback. Every arm starts with `case`.

A match guard is different from a [`guard let` statement](#1-guard-let-with-shadowing).
A false match guard tries the next arm. A failed `guard let` enters an
`else` block that must leave the current scope.

### Qualifying a case and testing its payload

A **qualified case** spells out the enum name, as in `Job.running`.
A **guard** asks a further question, such as whether a running job
belongs to this worker. You can use either or both.

```finch
enum Job {
    case waiting
    case running(Int)
    case finished
}

func status(_ job: Job, on worker: Int) -> String {
    match job {
        case Job.waiting => "queued"
        case let Job.running(id) if id == worker => "running here"
        case let .running(id) => {
            let location = f"worker {id}"
            f"running on {location}"
        }
        case .finished => "done"
    }
}

func main() {
    precondition(status(.waiting, on: 2) == "queued")
    precondition(status(.running(2), on: 2) == "running here")
    precondition(status(.running(3), on: 2) == "running on worker 3")
    precondition(status(.finished, on: 2) == "done")
}
```

`Job.running` and `.running` select the same case. The subject `job`
already tells Finch which enum to use. If you spell out the name,
it must identify that enum. `OtherJob.running` cannot match a `Job`
even if both enums have a case called `running`.

Finch evaluates `id == worker` only after it has matched `.running`
and bound `id`. The next arm handles a different worker. Its block
uses the **last expression** as the value of the arm. A `return`
inside that block would leave `status` immediately. In the earlier
`classify` example, `return .first` would exit `classify` before
assigning `good`.

A qualified case of a generic enum takes its type arguments from its payload
and from the place that uses it. `Optional.some(3)` is an `Int?`. `Result.ok(3)`
says nothing about the error, so the context has to:

```finch
func main() {
    let count = Optional.some(3)
    let saved: Result<Int, String> = Result.ok(3)
    let other = Result<Int, String>.ok(4)
    precondition(count == .some(3) && saved.isOk && other.isOk)
}
```

**Reject** the binding below. `E0367` points to `Result.ok(3)`. Nothing gives
a type for `E`.

```finch,compile_fail
func main() {
    let saved = Result.ok(3)
}
```

### Why a guard still needs a fallback

A guarded arm can fail. When Finch checks that a `match` covers all
inputs, it counts only the unguarded arms. Keep a general pattern
after a more specific guard. Covering the remaining cases explicitly
lets the compiler tell you if you later add a case to the enum.

**Reject** this function because a present value such as `-1` falls
through both arms. Add `case .some(_) => false` after the guarded arm.

```finch,compile_fail
func isPositive(_ value: Int?) -> Bool {
    match value {
        case let .some(n) if n > 0 => true
        case .none => false
    }
}
```

Putting `case .some(_)` first would make the guarded arm unreachable.
Finch reports that ordering mistake too.

### Matching signed zeros

Floating-point patterns use the same equality as `==`. A single
`case 0.0` matches both signs. To distinguish them, guard the first
arm with a check of the sign bit.

```finch
func signOfZero(_ value: Float64) -> String {
    match value {
        case 0.0 if value.toBits() == 0x8000_0000_0000_0000 => "negative"
        case 0.0 => "positive"
        case _ => "nonzero"
    }
}

func main() {
    precondition(signOfZero(-0.0) == "negative")
    precondition(signOfZero(0.0) == "positive")
}
```

**Reject** the second arm below. Finch reports `E0310` at `case -0.0`
because the first arm already covers it.

```finch,compile_fail
func signOfZero(_ value: Float64) -> String {
    match value {
        case 0.0 => "positive"
        case -0.0 => "negative"
        case _ => "nonzero"
    }
}
```

## Or-patterns, wildcards, and multi-statement arms

Combine multiple cases that share one branch with `|`, ignore values with `_`, and use `{ ... }` when an arm needs multiple statements:

```finch
# pub enum JobStatus: Equatable, Debug {
#     case queued
#     case running(Int)
#     case completed(Int)
#     case failed(String)
# }
enum HttpMethod {
    case get
    case head
    case post
    case put
    case delete
}

func isReadOnly(_ method: HttpMethod) -> Bool {
    return match method {
        case .get | .head => true
        case .post | .put | .delete => false
    }
}

func logStatus(_ status: JobStatus) {
    match status {
        case let .failed(reason) => {
            print(f"ERROR: {reason}")
        }
        case _ => {
            print("status ok")
        }
    }
}
```

### Arms whose value is ignored

The arms need one type only if something reads the result. A `match` used as
a statement can mix them. The same applies to `if` and `else`.

```finch
class Report { var lines: [String] = [] }
impl Report {
    func add(_ line: String) -> Report {
        self.lines = self.lines.appending(line)
        return self
    }
}

func record(_ code: Int, in report: Report) {
    match code {
        case 0 => report.add("ok")          // Report, ignored
        case _ => print(f"code {code}")     // Void
    }
}

let report = Report()
record(0, in: report)
assert(report.lines == ["ok"])
```

An ignored `Result` still gets the warning `L0018`.

**Reject** mixed arms when the value is used. Finch reports `E0371` at the
arm that differs.

```finch,compile_fail
let label = match 1 {
    case 0 => "zero"
    case _ => 1
}
```

### Sharing a guard across alternatives

A warehouse counts units sent to or received from Cork, but only in
shipments of ten units or more. The two cases store the city and the
quantity in different positions. One guard can still check both values.

```finch
enum Shipment {
    case received(units: Int, from: String)
    case sent(to: String, units: Int)
}

func bulkUnitsForCork(_ shipment: Shipment) -> Int {
    match shipment {
        case let .received(n, city) | .sent(city, n) if city == "Cork" && n >= 10 => n
        case _ => 0
    }
}

func main() {
    precondition(bulkUnitsForCork(.received(units: 12, from: "Cork")) == 12)
    precondition(bulkUnitsForCork(.sent(to: "Cork", units: 10)) == 10)
    precondition(bulkUnitsForCork(.sent(to: "Cork", units: 9)) == 0)
    precondition(bulkUnitsForCork(.received(units: 12, from: "Dublin")) == 0)
}
```

Every alternative must bind the **same names**. Each name must have
the **same type** in every alternative. Here the guard and the arm body
can always use `n` as an `Int` and `city` as a `String`. Finch takes the
bindings from the first matching alternative and checks the guard once.
If the guard is false, Finch tries the next arm.

**Reject** `case let .received(n, city) | .sent(city, count)` because the
second alternative leaves `n` unbound.

**Reject** the following example because `n` would be an `Int` in
`.received` and a `String` in `.sent`. Use `.sent(_, n)` to bind the quantity.

```finch,compile_fail
# enum Shipment {
#     case received(units: Int, from: String)
#     case sent(to: String, units: Int)
# }
func units(_ shipment: Shipment) -> Int {
    match shipment {
        case let .received(n, _) | .sent(n, _) => n
    }
}
```

### Nested pattern matching

Patterns compose cleanly across nested enums, tuples, and `Result` / `Optional` values:

```finch
# func describeOutcome(_ outcome: Result<String?, String>) -> String {
match outcome {
    case let .ok(.some(name)) => f"found {name}"
    case .ok(.none) => "not found"
    case let .err(reason) => f"error: {reason}"
}
# }
```

### Patterns in `let`, `var` and `for`

A `let`, a `var` and a `for` bind names without a test, and have no other
branch to take. Their pattern must therefore match every value of its type.
A tuple does, and so does an enum with one case, `.ok` of a
`Result<T, Never>` and a list of alternatives that names every case:

```finch
enum Reading { case value(Int, String) }

enum Shape {
    case circle(Int)
    case square(Int)
}

func certain() -> Result<Int, Never> { .ok(7) }

func size(_ shape: Shape) -> Int {
    let .circle(side) | .square(side) = shape
    return side
}

func main() {
    let .value(degrees, unit) = Reading.value(21, "C")
    let .ok(count) = certain()
    var total = count
    for (index, .value(n, _)) in [(1, Reading.value(2, "a")), (2, Reading.value(3, "b"))] {
        total += index * n
    }
    print(f"{degrees}{unit} {size(.square(4))} {total}")    // 21C 4 15
}
```

**Reject** a pattern that can fail. Finch reports `E0312` at the pattern and
names a case that it does not match, here `.err(_)`:

```finch,compile_fail
func first(_ result: Result<Int, String>) -> Int {
    let .ok(value) = result
    return value
}
```

```text
error[E0312]: `let` pattern does not match `.err(_)`
  |
2 |     let .ok(value) = result
  |         ^^^^^^^^^^ missing case `.err(_)`
  |
  = help: `let` binds without a test. Use `guard let` or `if let` for an optional, `guard case let` for one case, or `match`
```

Say what happens in the other case: `guard let` or `if let` opens an optional,
`guard case let` and `if case let` test one case, and `match` handles all of them.

```finch
func first(_ result: Result<Int, String>) -> Int {
    guard case let .ok(value) = result else { return 0 }
    return value
}

func main() {
    print(f"{first(.ok(3))} {first(.err("bad"))}")    // 3 0
}
```

The same holds for a literal, as in `let 1 = n`, for a case inside a tuple,
as in `let (.some(a), b) = pair`, and for the items of a loop:

```finch,compile_fail
func sum(_ results: [Result<Int, String>]) -> Int {
    var total = 0
    for .ok(value) in results { total += value }
    return total
}
```

Name the item and test it in the body:

```finch
func sum(_ results: [Result<Int, String>]) -> Int {
    var total = 0
    for result in results {
        guard case let .ok(value) = result else { continue }
        total += value
    }
    return total
}

func main() {
    print(f"{sum([.ok(1), .err("bad"), .ok(2)])}")    // 3
}
```

The rule looks through a payload that is declared as an associated type. The
cases counted are those of the type the implementation gives, or of the type
a `where` clause names. Here `Lines.Item` is `Result<String, String>`, so
`.one(.ok(text))` leaves `.one(.err(_))` out:

```finch,compile_fail
trait Source {
    associatedtype Item
    func next() -> Self.Item
}

enum Wrap<S: Source> { case one(S.Item) }

struct Lines { let path: String }

impl Source for Lines {
    func next() -> Result<String, String> { .err("closed") }
}

func text(_ wrapped: Wrap<Lines>) -> String {
    let .one(.ok(text)) = wrapped
    return text
}
```

## Optionals (`T?`)

Finch has no null references for ordinary types. A value that might be absent is written `T?` (shorthand for `Optional<T>`), which is an enum with two cases: `.some(T)` and `.none` (also written `nil`):

```finch
let present: String? = .some("Ada")
let missing: String? = nil
```

You cannot use a `String?` where a `String` is expected without explicitly handling the `nil` case. To decide something about an optional, unwrap it first. Finch offers five ergonomic tools for that.

### Writing `.some`

Finch does not wrap a value for you. Where a `T?` is expected, write `nil` or `.some(value)`:

```finch
func port(of scheme: String) -> Int? {
    match scheme {
        case "http" => .some(80)
        case "https" => .some(443)
        case _ => nil
    }
}
```

**Reject** the bare value. The error points at `80`, and [`finch lint --fix`](testing-formatting-and-editors.md#adding-a-missing-some)
adds the missing `.some(...)`:

```finch,compile_fail
func port(of scheme: String) -> Int? {
    if scheme == "http" { return 80 }
    return nil
}
```

```text
error[E0371]: type mismatch in return value: expected `Int?`, found `Int`
  = help: Finch does not wrap values for you. Write `.some(value)`. `finch lint --fix` can do it
```

### 1. `guard let` with shadowing

`guard let` unwraps an optional for the rest of the enclosing scope and forces an early exit (`return`, `break`, or `continue`) when the value is `nil`. Writing `guard let name else` unwraps `name` and shadows the optional binding with the non-optional value:

```finch
func formatBadge(_ nickname: String?) -> String {
    guard let nickname else {
        return "[guest]"
    }
    // `nickname` has type `String` here
    return f"[{nickname}]"
}
```

You can also bind a new name: `guard let user = lookupUser(id) else { return nil }`.

### 2. `if let` and `else if let`

Use `if let` when the unwrapped value is only needed inside one branch:

```finch
func greetIfPresent(_ name: String?, fallback: String?) {
    if let name {
        print(f"Hello, {name}!")
    } else if let fallback {
        print(f"Hello, {fallback}!")
    } else {
        print("Hello, traveler!")
    }
}
```

To test the value as well, add a condition after a comma. The name already
stands for the content there:

```finch
func isPlainWeb(_ port: Int?) -> Bool {
    if let port, port == 80 { return true }
    return false
}
```

**Reject** a comparison with the optional itself. A missing port is not 80,
and the reader should see that the program thought of it:

```finch,compile_fail
func isPlainWeb(_ port: Int?) -> Bool { port == 80 }
```

```text
error[E0371]: type mismatch in comparison operand: expected `Int?`, found `Int`
  = help: `port` may be `nil`. Unwrap it first: `guard let port else { ... }`, `if let port, port == 80 { ... }` or a `match`
```

In a test, where a missing value is just a failure, `#expect(port == .some(80))`
is short and compares both states.

### Naming the parts of a tuple

A condition takes a tuple apart as [a `let` statement does](basics.md#tuples).
`guard let`, `if let` and `while let` accept names, `_` and further tuples:

```finch
import strings

func readSetting(_ line: String) -> (String, String)? {
    guard let (key, value) = strings.splitOnce(line, separator: "=") else { return nil }
    return .some((key.trimmed(), value.trimmed()))
}

func main() {
    if let (key, _) = readSetting("color = green") { print(key) }    // color
    let birds = ["wren", "crow"].enumerated().iter()
    while let (index, bird) = birds.next() { print(f"{index} {bird}") }
}
```

Write a type after the name if the value alone does not say it. It is the
type **inside** the optional:

```finch
import json

struct Reply { let text: String }

impl Reply {
    func value<T: Decode>() -> T? {
        let read: Result<T, JsonError> = json.decode(self.text)
        return read.ok()
    }
}

func main() {
    let reply = Reply(text: "80")
    if let port: Int = reply.value() { print(port) }    // 80
}
```

`let` opens **one** optional, the one on the right. Optionals inside the
tuple stay optionals. For two values that may both be missing, write
two conditions: `if let a = x, let b = y`.

**Reject** `if let (a, b) = (x, y)`. The pair itself is always there, so
Finch reports `E0335` and suggests the two conditions:

```finch,compile_fail
func sum(_ x: Int?, _ y: Int?) -> Int {
    if let (a, b) = (x, y) { return a + b }
    return 0
}
```

`let` only names things. A pattern that tests a value needs `case let`, as in
`if case let .some((1, name)) = entry`.

### 3. `while let`

Use `while let` to pull values until a source returns `nil` (for example, draining a custom cursor):

```finch
# class DemoCursor {
#     var remaining: Int
# }
# impl DemoCursor {
#     func next() -> Int? {
#         if self.remaining <= 0 { return nil }
#         self.remaining -= 1
#         return .some(self.remaining)
#     }
# }
# func process(_ item: Int) { let _ = item }
# let cursor = DemoCursor(remaining: 2)
while let item = cursor.next() {
    process(item)
}
```

### 4. Optional chaining (`?.`)

`?.` calls a method or reads a property only when the receiver is `.some`, short-circuiting to `nil` otherwise:

```finch
struct User {
    let displayName: String
}

func upperName(_ user: User?) -> String? {
    user?.displayName?.uppercased()
}
```

The receiver runs once. If it is missing, Finch skips the arguments as
well. A member that already returns `T?` leaves the whole expression
with type `T?`. A member returning `T` gives you `T?` too.

```finch
struct Order { let total: Int }

func main() {
    var quotes = 0
    let quote = { () -> Int in
        quotes += 1
        return 25
    }
    let missing: Order? = nil
    let original: Order? = .some(Order(total: 10))
    let skipped = missing?.copy(total: quote())
    let updated = original?.copy(total: quote())
    assert(skipped.isNone && quotes == 1)
    assert(updated?.total == .some(25))
    assert(original?.total == .some(10))
}
```

**Reject** `count?.0` for `count: Int?`. The value inside the optional is
an integer. Only a tuple has a positional member such as `.0`.

Each `?.` handles one layer, for positions as for names. For
`nested: ((Int, Int), Int)?` write `nested?.0?.1`. **Reject**
`nested?.0.1`: `nested?.0` is a `(Int, Int)?`, and E0355 marks the `.1`
that reads a position of it.

Notice that `?.` is reserved strictly for optionals. For `Result<T, E>` propagation, see [Typed Errors with `Result` and `?`](error-handling.md).

### 5. Nil-coalescing (`??`) and `.unwrapOr(...)`

Provide a default value when an optional is `nil` with `??` (or `.unwrapOr(...)`):

```finch
# let configuredHost: String? = nil
# let optionalLabel: String? = .some("web")
let host = configuredHost ?? "127.0.0.1"
let label = optionalLabel.unwrapOr("unnamed")
```

You can also transform the inner value of an optional without unwrapping it manually using `.map`:

```finch
# let optionalName: String? = .some("Finch")
let length: Int? = optionalName.map { name in name.count }
```

For the complete `Optional<T>` API and algebraic helpers (`Pair`, `Either`, and batch combinators via `import collections`), see [Optional, Result & Algebraic Helpers](stdlib/option-and-result.md).

Next, learn how Finch handles recoverable failures with typed errors in [Typed Errors with `Result` and `?`](error-handling.md).
