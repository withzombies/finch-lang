# Bug — All tasks meet at one counter

**Status** — Fixed on 23 December 2026. The counter is [divided into two parts for each
core](rfcs/open/unreachable-actors.md#the-proposal-divide-the-counter). In
`stress/parallel_scaling.finch`, eight tasks with a shared object each took 73 to 84 times as long
as one task, and now 2.2 to 2.3 times. With a shared closure each it was 124 to 125 times, and now
1.4 times. How much a Wisp server gains is not measured yet. The text below describes the state before.

**Severity** — High for servers. Programs stay correct, but more cores do not make them
faster.

**Affected** — Every build since actors were added on 19 December 2026 (`409e8024`).
Measured on macOS arm64 and Linux arm64. x64 was not tested.

## Summary

Finch counts the references to each object. When a task takes another reference to a shared
object, the runtime usually changes a second number too. That number belongs to the whole
process, and only one core can change it at a time. Tasks therefore wait for each other
even if they use different objects.

**Expected:** tasks that share nothing do not slow each other down. `AGENTS.md` says that
they "must not meet at a global counter or lock".
**Actual:** with 8 tasks, a small call takes about 100 times longer than with one.

## When it happens

All three must be true:

1. The object is **shared**. A task received it from another task once, even if only one
   task uses it now.
2. It **holds a reference**: a `String`, an array, a dictionary, a closure or another object.
   An object with only numbers and flags is not affected.
3. A task **takes another reference** to it. Passing it to a function does that. So does
   storing it or copying a struct that contains it.

Loading a `weak` reference to an object changes the same number.

Settings, routes, handlers, loggers and connection pools fit this description, and a server
uses them in every request. The program does not have to use actors.

## Reproduction

Each task passes an object of its own to a small function. The two classes differ only in
the second field:

```finch
import trace

// Each task calls `look` with an object of its own. The tasks share nothing.
class Numbers { let n: Int  let pad: Int }
class Named { let n: Int  let name: String }

func lookNumbers(_ value: Numbers, _ k: Int) -> Int { value.n &+ k }
func lookNamed(_ value: Named, _ k: Int) -> Int { value.n &+ k }

let calls = 1_000_000

func numbers(_ value: Numbers) -> Int {
    var sum = 0
    for k in 0..<calls { sum = sum &+ lookNumbers(value, k) }
    return sum
}

func named(_ value: Named) -> Int {
    var sum = 0
    for k in 0..<calls { sum = sum &+ lookNamed(value, k) }
    return sum
}

// Runs `work` in this many tasks at once. Prints nanoseconds per call.
func measure(_ label: String, _ tasks: Int, _ work: ((Int) -> Int) & Send) {
    let start = trace.Instant.now()
    withScope { scope in
        for t in 0..<tasks { scope.spawn { _ = work(t) } }
    }
    print(f"{label}, {tasks} tasks: {trace.Instant.now().elapsedMicros(since: start) * 1_000 / calls} ns")
}

func main() {
    // Use every eighth object, so that no two tasks touch the same cache line.
    var plain: [Numbers] = []
    var text: [Named] = []
    for i in 0..<64 {
        plain = plain.appending(Numbers(n: i, pad: 0))
        text = text.appending(Named(n: i, name: f"object {i}"))
    }
    let (numbersOnly, withText) = (plain, text)
    for tasks in [1, 2, 4, 8] {
        measure("only numbers", tasks) { t in numbers(numbersOnly[t * 8]) }
        measure("with a String", tasks) { t in named(withText[t * 8]) }
    }
}
```

Run it with `finchc run retain_counter.finch --release`. Nanoseconds for one call, as the
range of three runs:

| Tasks | macOS, only numbers | macOS, with a `String` | Linux, only numbers | Linux, with a `String` |
| --- | --- | --- | --- | --- |
| 1 | 10 | 10 | 19–42 | 21–33 |
| 2 | 10–11 | 93–134 | 28–33 | 63–79 |
| 4 | 10–11 | 437–471 | 38–57 | 169–218 |
| 8 | 12–17 | **1,128–1,155** | 64–80 | **439–500** |

The macOS numbers are from an M5 Max with 18 cores and the compiler of 22 December. The
Linux numbers are from a build of 23 December in a virtual machine with 5 of the 10 cores
of an M4. That machine was busy, so only the difference between its columns means
something. The same build on macOS on the M4 gave 442 to 604 ns with 8 tasks.

## What it costs a real program

A small Wisp application, called without a network, answers about 70,000 requests per second
with one task and also with 16. With 8 tasks, one request takes 116 to 117 µs. In a copy of
the program that skips the counter it takes 43 to 44 µs. That copy only shows the cost. It
is not a repair, because the counter has a purpose. The RFC has
[all the measurements](rfcs/open/shared-object-calls.md#how-much-each-cause-matters).

## Cause

The number is `COLLECTOR.retains` in
[`arc/actors.rs`](../crates/finch-rt/src/arc/actors.rs). `rt_rc_inc` in
[`arc/header.rs`](../crates/finch-rt/src/arc/header.rs) adds one before it changes the count
of the object and subtracts one afterwards:

```rust,ignore
let _retain = unsafe { hdr.desc() }
    .visit_strong                               // the object holds other references
    .map(|_| super::actors::retain_guard());    // changes COLLECTOR.retains, twice
```

Actors that refer to each other in a circle never reach a count of zero, so Finch searches
for such groups. Before it frees one, it compares the counts a last time. No task may take a
reference to a member at that moment. The number tells the search whether any task is doing
so, and the search sets it to a special value to keep tasks out.

The protection is needed, but it is too wide. It covers objects that can never be part of a
circle, and it uses one number for all cores.

From reading the code, there may be a second effect: the search gives up for the moment if
the number is not zero. In a busy server that could happen often, and unreachable actors
would stay in memory longer. We have not tested this.

## Why no test found it

`scripts/test-scaling.py` compares one task with eight, but none of its programs uses an
object that was shared. The count of the object itself was first blamed for this. It is a
separate, smaller cost, which appears only if several tasks use the *same* object.

## The repair

1. Add this program to the scaling test, so that the problem cannot return.
2. Split the counter into two parts for each core. A task uses one of them. The search closes
   all parts before it compares the counts. This covers every type, also closures and routes.

Only the runtime changes. A mistake here could free an object that is still in use, so the
proofs of the actor search, Miri and the sanitizers have to cover the new version. The RFC has [the design](rfcs/open/unreachable-actors.md#the-proposal-divide-the-counter),
[the alternatives](rfcs/open/unreachable-actors.md#alternatives) and
[the tests](rfcs/open/unreachable-actors.md#what-step-1-needs).

## Until then

Programs do not have to change. If a profile shows `rt_rc_inc` at the top, read the fields
that a hot loop needs once, before the loop, and pass those instead of the object. Reading a
number from a shared object does not touch the counter.
