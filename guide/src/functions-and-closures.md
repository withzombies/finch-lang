# Functions, Argument Labels, and Closures

Finch borrows Swift's readability for function calls while keeping name resolution simple and predictable: argument labels are part of a function's identity, and there is no type-based overloading.

## Defining and calling functions

Declare a function with `func`, explicit parameter types, and a return type after `->` (omit `-> Void` when a function returns nothing). The last expression in a function body is returned implicitly, or you can write an explicit `return`:

```finch
func greet(person: String, times: Int) -> String {
    let line = "Hello, \(person)!\n"
    return line.repeating(times)
}

func main() {
    let message = greet(person: "Ada", times: 2)
    print(message)
}
```

By default, every parameter's name is also its **caller-side argument label**. You must pass arguments in their declared order with their labels: `greet(person: "Ada", times: 2)`.

## Custom external labels and `_`

Sometimes a call reads more naturally with a preposition at the call site and a noun inside the function body. Write `<externalLabel> <internalName>: Type`:

```finch
func send(_ message: String, to recipient: String, retryCount: Int = 3) {
    print("Sending '\(message)' to \(recipient) (retries=\(retryCount))")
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
func format(_ value: Int) -> String { "\(value)" }
func format(_ value: Float64) -> String { "\(value)" }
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
    print("visited=\(visits), evens=\(evens)") // visited=6, evens=3
}
```

You do not write `@escaping` or lifetime annotations on closures. The compiler infers automatically whether a closure runs inline, gets stored in a data structure, or crosses into another task. If a closure tries to capture a local `var` or task-local class instance and send it to a parallel task, the compiler catches the data race at compile time (see [Task Isolation and `sending` Transfers](isolation-and-sending.md)).

Next, learn how Finch models data with immutable value structs and reference-counted classes in [Structs, Synthesized `copy`, and Classes](structs-and-classes.md).
