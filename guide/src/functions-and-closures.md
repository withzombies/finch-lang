# Functions, Argument Labels, and Closures

Finch borrows Swift's readability for function calls while keeping name resolution simple and predictable: argument labels are part of a function's identity, and there is no type-based overloading.

## Defining and calling functions

Declare a function with `func`, explicit parameter types, and a return type after `->` (omit `-> Void` when a function returns nothing). The last expression in a function body is returned implicitly, or you can write an explicit `return`:

```finch
func greet(person: String, times: Int) -> String {
    let line = f"Hello, {person}!\n"
    return line.repeating(times)
}

func main() {
    let message = greet(person: "Ada", times: 2)
    print(message)
}
```

A function without a return type can also end with a call that returns something.
Nobody gets that value, so Finch releases it before the function returns.

By default, every parameter's name is also its **caller-side argument label**. You must pass arguments in their declared order with their labels: `greet(person: "Ada", times: 2)`.

### Where can a declaration stand?

Functions and types belong to a module. Declare them at the top level of a
file. Methods stand in an `impl` block. For a helper that only one function
needs, write a closure:

```finch
func main() {
    let twice = { (n: Int) -> Int in n * 2 }
    precondition(twice(21) == 42)
}
```

**Reject** `func twice` below. `E0129` points to the declaration and shows
the closure. The same error stands at a `struct`, `class`, `enum`, `actor`,
`trait`, `impl` or `typealias` inside a function.

```finch,compile_fail
func main() {
    func twice(_ n: Int) -> Int { n * 2 }
    print(twice(21))
}
```

### How many parameters can a function take?

Finch allows up to **32 parameters** in a function, method, initializer,
closure or function type. A parameter with a default still counts even
when you omit the argument. The implicit `self` and values captured from
the surrounding code do not count.

When several arguments describe the same thing, group them in a struct.
For example, the position and size of a window can travel together.

```finch
struct Frame {
    let x: Int
    let y: Int
    let width: Int
    let height: Int
}

func fits(_ frame: Frame, inside outer: Frame) -> Bool {
    frame.x >= outer.x && frame.y >= outer.y &&
        frame.x + frame.width <= outer.x + outer.width &&
        frame.y + frame.height <= outer.y + outer.height
}

func main() {
    let screen = Frame(x: 0, y: 0, width: 1280, height: 720)
    let window = Frame(x: 10, y: 20, width: 320, height: 200)
    precondition(fits(window, inside: screen))
}
```

**Reject** the declaration below. `E0128` points to `extra`, the
33rd parameter. Giving it a default still leaves 33 parameters.

```finch,compile_fail
func configure(
    a1: Int, a2: Int, a3: Int, a4: Int, a5: Int, a6: Int, a7: Int, a8: Int,
    b1: Int, b2: Int, b3: Int, b4: Int, b5: Int, b6: Int, b7: Int, b8: Int,
    c1: Int, c2: Int, c3: Int, c4: Int, c5: Int, c6: Int, c7: Int, c8: Int,
    d1: Int, d2: Int, d3: Int, d4: Int, d5: Int, d6: Int, d7: Int, d8: Int,
    extra: Int = 0
) {}
```

## Custom external labels and `_`

In a declaration, `_` removes a caller label. In `let _ = work()` it
discards the result. **Reject** `double(_)` at the underscore. There is
no value to pass. Write `double(21)` or use a named variable.

Sometimes a call reads more naturally with a preposition at the call site and a noun inside the function body. Write `<externalLabel> <internalName>: Type`:

```finch
func send(_ message: String, to recipient: String, retryCount: Int = 3) {
    print(f"Sending '{message}' to {recipient} (retries={retryCount})")
}

func main() {
    send("Deployment finished", to: "ops-channel")
    send("Alert: high latency", to: "oncall", retryCount: 5)
}
```

Three rules work together here:

1. **Omit a caller label with `_`.** In `func send(_ message: String, ...)`, callers pass `"Deployment finished"` positionally without writing `message:`.
2. **Separate external and internal names.** In `to recipient: String`, callers write `to: "ops-channel"`, while the body uses `recipient`.
3. **Default arguments.** `retryCount: Int = 3` lets callers omit `retryCount:` when the default is what they want.

A default must be [a constant](actors-locks-and-cleanup.md#what-a-constant-can-hold), such as
a number, a text, a list, an enum case or a struct made of constants. The declared type tells
Finch which enum owns `.replace` and what elements belong in `[]`.
You can supply a later label while leaving earlier defaults in place.

```finch
enum IfPresent {
    case keep
    case replace
}

func choose(policy: IfPresent = .replace, ignoring: [String] = []) -> Int {
    return match policy {
        case .keep => 0
        case .replace => 1 + ignoring.count
    }
}

func main() {
    assert(choose() == 1)
    assert(choose(ignoring: ["*.tmp"]) == 2)
    assert(choose(policy: .keep) == 0)
}
```

**Reject** `func choose(policy: IfPresent = .merge)`. The enum has
no case named `merge`. A case that needs a payload has to get it, as in
`.limited(to: 3)`.

A default can use a private name of the module that declares the function. Callers in other
modules get the value.

### When a comparison can be a constant

Finch can compare plain enum cases at compile time when it generates
`Equatable` for you. If you implement `equals`, your code decides what
counts as equal. Compare the values in a function so that code can run.

For example, both spellings of gray below mean the same color.

```finch
enum Spelling {
    case gray
    case grey
}

impl Equatable for Spelling {
    func equals(_ other: Spelling) -> Bool { true }
}

let us: Spelling = .gray
let uk: Spelling = .grey

func main() {
    precondition(us == uk)
}
```

**Reject** a comparison that needs handwritten `equals` in a module
constant (`E0405`) or a default argument (`E0301`). Finch points at the
comparison. The same rule applies inside tuples or optionals. Testing
an optional against `nil` only checks whether a value is present.

```finch,compile_fail
# enum Spelling {
#     case gray
#     case grey
# }
# impl Equatable for Spelling {
#     func equals(_ other: Spelling) -> Bool { true }
# }
# let us: Spelling = .gray
# let uk: Spelling = .grey
let same = us == uk
func compare(useAlias: Bool = us == uk) -> Bool { useAlias }
# func main() { print(same) }
```

## Labels are part of the name (no type overloading)

In Finch, a function's full identity includes its ordered argument labels. That means two functions in the same scope can share a base name **only if their argument label sequences differ**:

```finch
func parse(_ text: String) -> Int {
    // Parse base-10 integer
    return 10
}

func parse(_ text: String, radix: Int) -> Int {
    // Parse with an explicit radix
    return radix
}
```

These two functions have distinct identities — `parse(_:)` and `parse(_:radix:)` — so there is never ambiguity at the call site.

By contrast, declaring two functions with the **same base name and the same labels** but different parameter types is rejected at compile time:

```finch,compile_fail
// Compile-time error: duplicate declaration `format(_:)`
// Finch does not overload by parameter type.
func format(_ value: Int) -> String { f"{value}" }
func format(_ value: Float64) -> String { f"{value}" }
```

Instead, give each operation a descriptive label or name — such as `format(int:)` and `format(float:)`, or define a trait (see [Traits, Generics, and Existentials](traits-and-generics.md)). The standard library follows this exact rule: `Array.contains(_:)` checks for an element equal to a value, while `Array.contains(where:)` takes a predicate closure.

## Closures

Closures are first-class function values with ordinary function types like `(Int) -> Int` or `(String, Int) -> Bool`. Write a closure with `{ params in body }`, or `{ body }` when it takes no parameters:

```finch
let double: (Int) -> Int = { n in n * 2 }
let add: (Int, Int) -> Int = { a, b in a + b }

print(double(21))    // 42
print(add(19, 23))   // 42
```

When a closure is passed to a function that already specifies the expected parameter types, you do not need to annotate the closure's parameter or return types — the compiler infers them from context.

**Reject** the next binding at `n`. The closure has no expected
function type, so Finch cannot infer the parameter type. Use the
`(Int) -> Int` annotation from `double` above.

```finch,compile_fail
func main() {
    let double = { n in n * 2 }
}
```

A closure with a result follows the same rule as a named function. Every
path that finishes normally must supply a value. You can mix early
`return` statements with a final expression.

```finch
let price: (Int) -> Int = { count in
    if count <= 0 { return 0 }
    let subtotal = count * 3
    subtotal + 2
}
assert(price(0) == 0 && price(4) == 14)
```

**Reject** `let price: (Int) -> Int = { n in if n > 0 { return n } }`.
A call with zero would finish without producing an `Int`.

A closure that uses [`?`](error-handling.md#propagating-errors-with-postfix-)
returns early with a `Result`. Write that type before `in`, unless the
context already gives it:

```finch
func load(_ n: Int) -> Result<Int, String> {
    if n < 0 { return .err("negative") }
    return .ok(n)
}

func main() {
    let next = [1, -1].map { n -> Result<Int, String> in
        let value = load(n)?
        return .ok(value + 1)
    }
    precondition(next == [.ok(2), .err("negative")])
}
```

**Reject** the same closure without its result type. `E0361` points to
`load(n)?` and shows the type to write.

```finch,compile_fail
func load(_ n: Int) -> Result<Int, String> { .ok(n) }

func main() {
    let next = [1, 2].map { n in
        let value = load(n)?
        return .ok(value + 1)
    }
}
```

### Saving a method for later

Use `listener.localPort()` to read the port now. Leave off the parentheses
to save the operation. The resulting function remembers which listener to
use, even when you pass it to a helper. Finch evaluates the receiver once
when you save the method.

```finch
import io

func describe(_ readPort: () -> Int) -> String {
    f"port {readPort()}"
}

func main() -> Result<Void, IOError> {
    return io.withListener("127.0.0.1:0") { listener in
        let port = listener.localPort
        precondition(describe(port) == f"port {listener.localPort()}")
        return .ok(())
    }
}
```

Saving a method keeps its receiver alive. A method such as `file.readLine`
still observes the same cursor and any explicit `close()` on that file.

**Reject** `counter.read` below. A saved method would retain the
[noncopyable storage](stdlib/sync.md). The compiler points to the
method reference. Use `let count = counter.read()` for a snapshot.

```finch,compile_fail
func main() {
    let counter = Atomic<Int>(0)
    let read = counter.read
    print(read())
}
```

### Passing a function by its name

The name of a function is a value too. If several functions share the name,
add the argument labels. This also works for `print`:

```finch
func double(_ n: Int) -> Int { n * 2 }
func scale(_ n: Int) -> Int { n * 10 }
func scale(_ n: Int, by factor: Int) -> Int { n * factor }

func main() {
    precondition([1, 2].map(double) == [2, 4])
    precondition([1, 2].map(scale(_:)) == [10, 20])
    [1, 2].forEach(print(_:))
}
```

`module.name` is a value if the module has one function with that name. Write
a closure for a name with several forms, for a static function, and for a
method of a value that comes later:

```finch
import strings

struct Order { let size: Int }

impl Order {
    static func parse(_ text: String) -> Order { Order(size: text.count) }
}

func main() {
    let numbers = ["1", "2"].map { text in Int.parse(text) }
    let orders = ["a", "bb"].map { text in Order.parse(text) }
    precondition(numbers.count == 2 && orders[1].size == 2)
}
```

**Reject** `Order.parse` as an argument. `E0357` points to it and shows the
closure.

```finch,compile_fail
struct Order { let size: Int }

impl Order {
    static func parse(_ text: String) -> Order { Order(size: text.count) }
}

func main() {
    let orders = ["a", "bb"].map(Order.parse)
}
```

### Trailing closures

If the last parameter of a function is a closure, you can write it outside the closing parenthesis — and omit empty `()` altogether when it is the only argument:

```finch
let scores = [12, 5, 18, 9]

let doubled = scores.map { n in n * 2 }
let high = doubled.filter { n in n >= 20 }
let total = high.reduce(0) { acc, n in acc + n }
print(total) // 60
```

Notice that the **first** trailing closure is always unlabeled, even if its parameter has a name.

This shortcut applies outside the parentheses. If the declared label
is `body:`, `run { work() }` and `run(body: { work() })` agree.
**Reject** `run({ work() })` because the ordinary argument list still
requires `body:`.

The generated initializer of a struct or a class follows the same rule for
[a field that holds a function](structs-and-classes.md#a-closure-after-the-parentheses):
`Step(name: "double") { n in n * 2 }`.

### Multiple trailing closures

When a function ends with two or more closure parameters, the first trailing closure is unlabeled and each subsequent trailing closure carries its external label in declaration order. You will see this pattern throughout Finch, most famously in `scoped`:

```finch
# func computeWork() -> Int { 42 }
# func releaseTemporaryState() {}
# func demo() {
let value = scoped {
    computeWork()
} onExit: {
    releaseTemporaryState()
}
# let _ = value
# }
```

Here `{ computeWork() }` is the first trailing closure and `onExit: { releaseTemporaryState() }` is the labeled second trailing closure.

## Capturing values in closures

Closures can capture bindings from their enclosing scope.

- Capturing an immutable `let` value lets both the outer scope and the closure read it freely.
- Capturing a mutable `var` binding **within a single task** shares that variable, so mutations inside the closure are visible afterward:

```finch
func countMatching(_ items: [Int], _ predicate: (Int) -> Bool) -> Int {
    var matched = 0
    for item in items {
        if predicate(item) {
            matched += 1
        }
    }
    return matched
}

func main() {
    var visits = 0
    let evens = countMatching([1, 2, 3, 4, 5, 6]) { n in
        visits += 1
        return n % 2 == 0
    }
    print(f"visited={visits}, evens={evens}") // visited=6, evens=3
}
```

A shared `var` can be declared first and given its value later, as long as
each path assigns it once before the closure. Finch rejects an assignment
that may or may not be the first one:

```finch,compile_fail
func main() {
    var visits: Int
    if 1 < 2 { visits = 1 }
    visits = 2 // error: `visits` needs an initial value because a closure shares it
    let visit = { visits += 1 }
    visit()
}
```

You do not write `@escaping` or lifetime annotations on closures. The compiler infers automatically whether a closure runs inline, gets stored in a data structure, or crosses into another task. If a closure tries to capture a local `var` or task-local class instance and send it to a parallel task, the compiler catches the data race at compile time (see [Task isolation and `move`](isolation-and-sending.md)).

When a Rust library takes a callback, keep the Finch closure on a Finch
task. [Closures and callbacks](rust-closures.md) shows how to offer a
trailing closure over a Rust reader and how to answer a Rust worker.

### Sharing a local variable without a heap allocation

A callback can refer directly to storage in the function that created it.
Here `forward` passes the callback to `twice`. The task can yield between
calls and both calls still update the same `ticks`.

```finch
import tasks

func twice(_ body: () -> Void) {
    body()
    tasks.yieldNow()
    body()
}

func forward(_ body: () -> Void) {
    twice(body)
}

func main() {
    var ticks = 0
    forward { ticks += 1 }
    print(ticks) // 2
}
```

The native compiler can keep the variable and its callbacks in the
creating function's stack frame when all their captures are integers,
`Bool` or `Float64`. It follows local aliases and direct calls to Finch
helpers. Every callback sharing the variable must stay in the same task
and finish before the creating function returns. A callback can run many
times, including across waits.

If one callback escapes through a return or stored value, all callbacks
sharing the variable keep heap storage. The compiler also uses the heap
when a nested closure captures the variable again, a loop can create the
same callback or variable repeatedly, or the callback passes through an
indirect or foreign call. If the compiler estimates that the extra storage
would exceed 4 KiB in one frame, it keeps the captures on the heap.
These choices leave the sharing rules unchanged.

### Returning a closure for use by child tasks

A function can hand back a closure to run in several tasks. Finch checks
the bindings the closure captures, even when a helper returns the result
of another function. Each call to `work` below prints `ready` once.
Both children finish before `withScope` returns.

```finch
func printer(_ label: String) -> () -> Void {
    return { print(label) }
}

func main() {
    let work = printer("ready")
    withScope { scope in
        scope.spawn(work)
        scope.spawn { work() }
    }
}
```

**Reject** the call to `scope.spawn(work)` below. The returned closure
keeps a shared, mutable `hits` binding. Calling `work()` in the creating
task is fine. To count across tasks, use an `Atomic<Int>` stored in a
shareable class.

```finch,compile_fail
func counter() -> () -> Void {
    var hits = 0
    return { hits += 1 }
}

func main() {
    let work = counter()
    withScope { scope in scope.spawn(work) }
}
```

Both closures have type `() -> Void`. That type alone cannot guarantee
that a callback is safe to share. Finch needs evidence about the captured
values at the point where you pass the callback to another task.

The check follows an immutable callback through an alias, a wrapper
closure such as `{ work() }`, or a helper that starts a child. For a
reassignable binding, every possible assignment must be safe. This
includes assignments in branches and loops that might never run.
If only one callback should reach the child, keep that callback in
a separate `let` binding.

### Storing a closure that several tasks call

An array, a class or an actor remembers only the type of a closure. Write
`& Send` after the parentheses to keep the guarantee in that type. Any
number of tasks can then call the closure at the same time.

```finch
struct Route {
    let path: String
    let answer: ((String) -> String) & Send
}

func greeting(_ word: String) -> Route {
    Route(path: "/hello", answer: { name in f"{word}, {name}" })
}

func call(_ route: Route, _ name: String) -> String {
    let answer = route.answer
    return answer(name)
}

func main() {
    let routes = [greeting("Hello"), Route(path: "/echo", answer: { name in name })]
    let route = routes[0]
    par let first = call(route, "Ada")
    par let second = call(route, "Grace")
    precondition(first + second == "Hello, AdaHello, Grace")
}
```

The same type works for a field, an enum payload, a collection element, a
result or an associated type. A `typealias` can give it a name, as in
`typealias Handler = ((Request) -> Response) & Send`. A struct is `Send`
when all its fields are, so an array of routes can go to every task.

Finch checks the captures where you write the closure. It can use fixed
`Send` values, actors, atomics held by a class and other sendable
closures. If it reads a `var`, it keeps the value from that moment and
misses later writes. A function or a method of a `Send` value also works.

**Reject** a sendable closure that writes to a `var`. Two calls could do so
at once. Finch reports `E0422` at the write and points to the closure.

```finch,compile_fail
struct Route { let answer: ((String) -> String) & Send }

func main() {
    var visits = 0
    let route = Route(answer: { name in
        visits += 1
        return name
    })
    let answer = route.answer
    print(answer("Ada"))
}
```

You can pass a sendable closure wherever the plain type is expected. A
plain closure becomes sendable only where Finch can still see its captures.
**Reject** taking one from an array, a class or an unknown function with
`E0421`. Its type no longer says what it captured.

```finch,compile_fail
struct Route { let answer: ((String) -> String) & Send }

func route(_ answers: [(String) -> String]) -> Route { Route(answer: answers[0]) }
```

A parameter of an ordinary function needs no mark, because Finch reads the
function's body. In `func add(_ answer: (String) -> String) -> Route`, a
body that stores `answer` in a `Route` makes each caller supply a sendable
closure. A [trait requirement](traits-and-generics.md#closures-passed-to-a-trait-method)
has no body to read, so it needs `& Send`.

### Functions that share an argument

`both` below runs `job` on two tasks. A direct call checks each closure, so
`both` needs no mark. Code that receives `both` as a value sees only
`(() -> Int) -> Int` and could pass it any closure.

```finch,compile_fail
class Held<T> { let value: T }

func use<T>(_ held: Held<T>, _ body: (T) -> Int) -> Int { body(held.value) }

func both(_ job: () -> Int) -> Int {
    par let a = job()
    par let b = job()
    return a + b
}

func main() {
    let held = Held(value: { () -> Int in 1 })
    print(use(held, both))
}
```

**Reject** with `E0421` at `both`. The same happens when you store such a
function, return it or pass it to a trait method. It is accepted where
every later call is still checked, as in `jobs.map(both)`, a local name or
a helper that passes on only its own parameters. To use the function
anywhere, declare its parameter as `(() -> Int) & Send`.

A closure that calls such a function shares its own argument, whether it
names the function, reads it from a variable or passes it to a helper.

A helper can also call back with an object that only its own task may use.
It then accepts every function that keeps the object there. Passing one
that shares its argument is an error at the call of `record`.

```finch
class Total { var sum: Int = 0 }
struct Entry { let total: Total }

func record(_ total: Total, _ body: (Entry) -> Int) -> Int {
    body(Entry(total: total))
}

func main() {
    let total = Total()
    _ = record(total) { entry in
        entry.total.sum += 5
        return entry.total.sum
    }
    print(total.sum)
}
```

### What a sendable closure returns

The closure can return a private object, such as a class with `var` fields.
Each call belongs to one task, and that task receives the result.

Next, learn how Finch models data with immutable value structs and reference-counted classes in [Structs, Synthesized `copy`, and Classes](structs-and-classes.md).
